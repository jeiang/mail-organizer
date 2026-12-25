//! Checking filing the owner never saw: confirm or reject automatic filings,
//! and act on suggested moves for mail already in a folder, a group at a time.

use super::*;
use axum::Form;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/review/apply", post(apply))
        .route("/review/undo", post(undo))
        .route("/review/refile", post(refile))
}

/// The newest live filed copy of each message, filed by an automatic stage and
/// not yet reviewed in that folder.
const AUTOMATIC: &str = "SELECT m.id, m.folder, m.from_domain, m.from_addr, m.subject, d.stage
     FROM filed_messages m
     JOIN decisions d ON d.id = (SELECT MAX(x.id) FROM decisions x JOIN messages s ON s.id = x.message_id
         WHERE s.account = m.account AND s.digest = m.digest AND x.dest = m.folder AND x.action = 'file'
         AND x.apply_state IN ('done', 'imported'))
     WHERE m.account = ?1 AND lower(m.folder) != 'misc' AND lower(m.folder) NOT LIKE 'misc/%'
     AND m.id = (SELECT MAX(c.id) FROM filed_messages c WHERE c.account = m.account AND c.digest = m.digest)
     AND d.stage NOT IN ('manual', 'refile', 'operator', 'retention')
     AND NOT EXISTS (SELECT 1 FROM reviews r WHERE r.account = m.account AND r.digest = m.digest AND r.folder = m.folder)
     ORDER BY m.date_ts DESC";

/// Open, unanswered suggestions whose message is still filed somewhere else and has nothing queued.
const SUGGESTED: &str = "SELECT s.id, m.folder, s.folder, m.from_domain, m.from_addr, m.subject, s.source
     FROM suggestions s
     JOIN filed_messages m ON m.id = (SELECT MAX(c.id) FROM filed_messages c WHERE c.account = s.account AND c.digest = s.digest)
     WHERE s.account = ?1 AND s.resolved IS NULL AND s.accepted IS NULL AND m.folder != s.folder
     AND NOT EXISTS (SELECT 1 FROM decisions d WHERE d.message_id = m.id AND d.apply_state = 'pending')
     ORDER BY m.date_ts DESC";

/// Groups shown at once, biggest first; the rest load as these are answered.
const GROUPS: usize = 60;
/// Messages listed per group; an answer to the group covers all of them.
const ITEMS: usize = 25;

pub(super) struct Review {
    pub total: usize,
    groups: Vec<Group>,
}

/// Messages from one sender domain that share an account, a kind, and folders.
struct Group {
    account: String,
    /// `s` for suggested moves, `a` for automatic filings.
    kind: &'static str,
    from: String,
    /// The suggested folder; none for automatic filings.
    to: Option<String>,
    domain: String,
    /// The stages or sources that decided, deduplicated.
    how: Vec<String>,
    /// `kind:id`, the sender, and the subject of each message.
    items: Vec<(String, String, String)>,
}

pub(super) fn load(c: &Connection, accounts: &[String]) -> anyhow::Result<Review> {
    let mut groups: BTreeMap<(String, &str, String, String, String), Group> = BTreeMap::new();
    for account in accounts {
        for (kind, sql) in [("s", SUGGESTED), ("a", AUTOMATIC)] {
            for mut r in rows(c, sql, std::slice::from_ref(account))? {
                let mut take = |i: usize| std::mem::take(&mut r[i]);
                let (id, from) = (take(0), take(1));
                let (to, rest) = if kind == "s" {
                    (Some(take(2)), 3)
                } else {
                    (None, 2)
                };
                let (domain, sender, subject, how) =
                    (take(rest), take(rest + 1), take(rest + 2), take(rest + 3));
                let how = stage_label(&how).to_owned();
                let g = groups
                    .entry((
                        account.clone(),
                        kind,
                        from.clone(),
                        to.clone().unwrap_or_default(),
                        domain.clone(),
                    ))
                    .or_insert_with(|| Group {
                        account: account.clone(),
                        kind,
                        from,
                        to,
                        domain,
                        how: Vec::new(),
                        items: Vec::new(),
                    });
                if !g.how.contains(&how) {
                    g.how.push(how);
                }
                g.items.push((format!("{kind}:{id}"), sender, subject));
            }
        }
    }
    let total = groups.values().map(|g| g.items.len()).sum();
    let mut groups: Vec<Group> = groups.into_values().collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.items.len()));
    groups.truncate(GROUPS);
    Ok(Review { total, groups })
}

pub(super) fn render(app: &App, review: &Review) -> Markup {
    let many = app.accounts.len() > 1;
    html! {
        section id="review" aria-label="Check filing" {
            form method="post" action="/review/apply" data-js {
                input type="hidden" name="csrf" value=(app.csrf.as_ref());
                p class="mute" {
                    "Right keeps teaching the sorter; wrong stops it and asks where the mail belongs. Move files a suggested message; keep leaves it. "
                    span data-total=(review.total) { (review.total) } " to check"
                    @if review.groups.len() == GROUPS { ", biggest groups first" } "."
                }
                @if review.groups.is_empty() { p class="empty" { "Nothing to check." } }
                @for g in &review.groups {
                    @let keys = g.items.iter().map(|i| i.0.as_str()).collect::<Vec<_>>().join(" ");
                    @let (yes, no) = if g.kind == "s" { ("Move all", "Keep all") } else { ("All right", "All wrong") };
                    div class="group" data-keys=(keys) {
                        div class="ghead" {
                            span class="n" { (g.items.len()) }
                            div class="grow" {
                                div {
                                    @match &g.to {
                                        Some(to) => { span class="chip" { (g.from) } " → " strong { (to) } }
                                        None => { strong { (g.from) } }
                                    }
                                    " from " strong { (g.domain) }
                                    span class="mute small" { " · " @if many { (g.account) " · " } @if g.kind == "s" { "suggested by " } (g.how.join(", ")) }
                                }
                                div class="samples" { @for (i, item) in g.items.iter().take(3).enumerate() { @if i > 0 { " · " } (subject_text(&item.2)) } }
                            }
                            @if g.kind == "a" {
                                button type="button" data-refile data-account=(g.account) data-key="m" { "Move to… " kbd { "m" } }
                            }
                            button type="submit" class="ok" name="pick" value={ "yes|" (keys) } data-group="yes" data-key="y" { (yes) " " kbd { "y" } }
                            button type="submit" class="bad" name="pick" value={ "no|" (keys) } data-group="no" data-key="n" { (no) " " kbd { "n" } }
                        }
                        details {
                            summary data-key="o" { "Show messages" }
                            @for (key, sender, subject) in g.items.iter().take(ITEMS) {
                                @let subject = subject_text(subject);
                                div class="item" data-keys=(key) {
                                    span class="s" { (subject) } span class="mute small s" { (sender) }
                                    button type="submit" class="ok" name="pick" value={ "yes|" (key) } aria-label={ "Yes: " (subject) } { "✓" }
                                    button type="submit" class="bad" name="pick" value={ "no|" (key) } aria-label={ "No: " (subject) } { "✗" }
                                }
                            }
                            @if g.items.len() > ITEMS { p class="mute small" { (g.items.len() - ITEMS) " more, answered with the group." } }
                        }
                    }
                }
            }
        }
    }
}

/// The answers in the form: each `pick` is `yes|kind:id kind:id…` or `no|…`.
fn answers(form: &[(String, String)]) -> anyhow::Result<Vec<(String, i64, bool)>> {
    let mut out = Vec::new();
    for (_, pick) in form.iter().filter(|(k, _)| k == "pick") {
        let (answer, keys) = pick.split_once('|').unwrap_or_default();
        let yes = match answer {
            "yes" => true,
            "no" => false,
            _ => anyhow::bail!("Unknown answer."),
        };
        for key in keys.split_whitespace() {
            let (kind, id) = key.split_once(':').unwrap_or_default();
            anyhow::ensure!(kind == "a" || kind == "s", "Unknown kind.");
            out.push((kind.to_owned(), id.parse()?, yes));
        }
    }
    anyhow::ensure!(!out.is_empty(), "Nothing selected.");
    Ok(out)
}

fn field<'a>(form: &'a [(String, String)], key: &str) -> &'a str {
    form.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .unwrap_or_default()
}

async fn apply(State(app): State<App>, Form(form): Form<Vec<(String, String)>>) -> Response {
    if !valid_csrf(&app, field(&form, "csrf")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let result = async {
        let answers = answers(&form)?;
        let moves = answers.iter().any(|(kind, _, yes)| kind == "s" && *yes);
        // Answers only record intent; the apply pass queues accepted moves
        // under its lock, so they never wait for a pass in progress.
        app.db
            .write(move |c| {
                let tx = c.transaction()?;
                let now = db::now();
                for (kind, id, yes) in answers {
                    owner::decide(&tx, &kind, id, yes, now)?;
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        Ok::<_, anyhow::Error>(moves)
    }
    .await;
    match result {
        Ok(moves) => {
            if moves {
                app.db.refresh.send_replace(());
            }
            done(!field(&form, "js").is_empty(), "/#review")
        }
        Err(e) => refused("Nothing was changed", e),
    }
}

/// Takes answers back, all or none; a Yes to a suggestion whose move is
/// already queued cannot be.
async fn undo(State(app): State<App>, Form(form): Form<Vec<(String, String)>>) -> Response {
    if !valid_csrf(&app, field(&form, "csrf")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let result = async {
        let answers = answers(&form)?;
        app.db
            .write(move |c| {
                let tx = c.transaction()?;
                for (kind, id, yes) in answers {
                    owner::forget(&tx, &kind, id, yes)?;
                }
                tx.commit()?;
                Ok(())
            })
            .await
    }
    .await;
    match result {
        Ok(()) => done(!field(&form, "js").is_empty(), "/#review"),
        Err(e) => refused("Nothing was undone", e),
    }
}

/// Moves a group's automatic filings to a folder the owner picked: each
/// `a:message_id` key becomes a re-sort from the folder it is in.
async fn refile(State(app): State<App>, Form(form): Form<BTreeMap<String, String>>) -> Response {
    let ids = keys(form.get("keys").map(String::as_str).unwrap_or_default());
    place(&app, &form, ids, false, "/#review").await
}

/// The message ids in a group's `a:message_id` keys.
fn keys(text: &str) -> anyhow::Result<Vec<i64>> {
    let mut ids = Vec::new();
    for key in text.split_whitespace() {
        let (kind, id) = key.split_once(':').unwrap_or_default();
        anyhow::ensure!(kind == "a", "Only automatic filings can be moved.");
        ids.push(id.parse()?);
    }
    anyhow::ensure!(!ids.is_empty(), "Nothing selected.");
    Ok(ids)
}
