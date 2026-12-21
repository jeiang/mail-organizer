//! Checking filing the owner never saw: confirm or reject automatic filings,
//! and act on suggested moves for mail already in a folder, a group at a time.

use super::*;
use axum::Form;
use rusqlite::{OptionalExtension, params};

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
                    "Right keeps teaching the sorter; wrong stops it. Move files a suggested message; keep leaves it. "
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
                    decide(&tx, &kind, id, yes, now)?;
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
                    forget(&tx, &kind, id, yes)?;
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
async fn refile(State(app): State<App>, Form(form): Form<Vec<(String, String)>>) -> Response {
    if !valid_csrf(&app, field(&form, "csrf")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let create = form.iter().any(|(k, _)| k == "create");
    let folder = field(&form, if create { "create" } else { "folder" })
        .trim()
        .to_owned();
    let result = async {
        anyhow::ensure!(
            rules::filing_destination(&folder),
            "{folder:?} is not a folder the sorter can file into."
        );
        let ids = keys(field(&form, "keys"))?;
        let account = account_of(&app, &ids).await?;
        let Some(config) = app.accounts.iter().find(|a| a.name == account) else {
            anyhow::bail!("Unknown account.");
        };
        file_now(&app, config, &ids, &folder, create).await
    }
    .await;
    match result {
        Ok((queued, now)) => {
            if let Some(out) = now
                && out.applied == 0
                && !queued.is_empty()
            {
                return not_moved(&app, &queued).await;
            }
            app.db.refresh.send_replace(());
            done(!field(&form, "js").is_empty(), "/#review")
        }
        Err(e) => refused("Nothing was moved", e),
    }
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

/// The one account every one of `ids` belongs to.
async fn account_of(app: &App, ids: &[i64]) -> anyhow::Result<String> {
    let ids = ids.to_vec();
    app.db
        .read(move |c| {
            let only = serde_json::to_string(&ids)?;
            let accounts: i64 = c.query_row(
                "SELECT COUNT(DISTINCT account) FROM messages \
                 WHERE id IN (SELECT value FROM json_each(?1))",
                [&only],
                |r| r.get(0),
            )?;
            match accounts {
                1 => {}
                0 => anyhow::bail!("Those messages are gone."),
                _ => anyhow::bail!("Those messages are in different accounts."),
            }
            Ok(c.query_row(
                "SELECT account FROM messages WHERE id IN (SELECT value FROM json_each(?1)) LIMIT 1",
                [&only],
                |r| r.get(0),
            )?)
        })
        .await
}

/// Reverses one `decide`.
fn forget(tx: &rusqlite::Transaction<'_>, kind: &str, id: i64, yes: bool) -> anyhow::Result<()> {
    if kind == "a" {
        tx.execute(
            "DELETE FROM reviews WHERE EXISTS (SELECT 1 FROM filed_messages f WHERE f.id = ?1
             AND f.account = reviews.account AND f.digest = reviews.digest AND f.folder = reviews.folder)",
            [id],
        )?;
    } else if yes {
        let n = tx.execute(
            "UPDATE suggestions SET accepted = NULL WHERE id = ?1 AND resolved IS NULL",
            [id],
        )?;
        anyhow::ensure!(
            n == 1,
            "the move is already moving; move it back from its folder"
        );
    } else {
        tx.execute(
            "UPDATE suggestions SET resolved = NULL, resolved_at = NULL WHERE id = ?1 AND resolved = 'dismissed'",
            [id],
        )?;
    }
    Ok(())
}

/// Records one answer: for an automatic filing (`a`, a message id), whether its folder is right;
/// for a suggestion (`s`, a suggestion id), whether to move it, which the next apply pass queues.
fn decide(
    tx: &rusqlite::Transaction<'_>,
    kind: &str,
    id: i64,
    yes: bool,
    now: f64,
) -> anyhow::Result<()> {
    if kind == "a" {
        tx.execute(
            "INSERT OR REPLACE INTO reviews (account, digest, folder, verdict, ts)
             SELECT account, digest, folder, ?2, ?3 FROM filed_messages WHERE id = ?1",
            params![id, if yes { "confirmed" } else { "rejected" }, now],
        )?;
        return Ok(());
    }
    anyhow::ensure!(kind == "s", "Unknown kind.");
    if yes {
        let found = tx
            .query_row(
                "SELECT account, folder FROM suggestions WHERE id = ?1 AND resolved IS NULL",
                [id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((account, dest)) = found else {
            return Ok(());
        };
        anyhow::ensure!(
            rules::destinations(tx, &account)?.contains(&dest) && rules::filing_destination(&dest),
            "{dest} does not exist in {account}."
        );
        tx.execute(
            "UPDATE suggestions SET accepted = ?2 WHERE id = ?1 AND resolved IS NULL",
            params![id, now],
        )?;
    } else {
        tx.execute(
            "UPDATE suggestions SET resolved = 'dismissed', resolved_at = ?2 WHERE id = ?1 AND resolved IS NULL",
            params![id, now],
        )?;
    }
    Ok(())
}

/// Queues a refile for each suggestion of `account` answered Yes, in answer
/// order so the latest wins, replacing anything pending for its message. A suggestion whose message is gone or
/// whose folder no longer exists is dismissed. Run under the apply lock.
pub fn queue_accepted(c: &mut Connection, account: &str) -> anyhow::Result<usize> {
    let tx = c.transaction()?;
    let now = db::now();
    let accepted: Vec<(i64, String, Option<i64>, Option<String>)> = tx
        .prepare(
            "SELECT s.id, s.folder, m.id, m.folder FROM suggestions s
             LEFT JOIN filed_messages m ON m.id = (SELECT MAX(c.id) FROM filed_messages c
                 WHERE c.account = s.account AND c.digest = s.digest)
             WHERE s.account = ?1 AND s.accepted IS NOT NULL AND s.resolved IS NULL
             ORDER BY s.accepted, s.id",
        )?
        .query_map([account], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let destinations = rules::destinations(&tx, account)?;
    let mut queued = 0;
    for (id, dest, message_id, current) in accepted {
        let resolved = match (message_id, current) {
            (Some(message_id), Some(current))
                if destinations.contains(&dest) && rules::filing_destination(&dest) =>
            {
                if current != dest {
                    let m = tx.query_row(
                        &format!(
                            "SELECT {} FROM messages m WHERE m.id = ?1",
                            rules::MESSAGE_COLUMNS
                        ),
                        [message_id],
                        rules::Message::from_row,
                    )?;
                    tx.execute(
                        "UPDATE decisions SET apply_state = 'skipped', apply_error = 'superseded'
                         WHERE message_id = ?1 AND apply_state = 'pending'",
                        [message_id],
                    )?;
                    let d = crate::router::Decision {
                        stage: crate::apply::REFILE,
                        action: "file",
                        dest: Some(dest),
                        key: None,
                        confidence: None,
                        detail: serde_json::json!({"from": current}),
                    };
                    crate::router::record(&tx, &m, &d, now, Some("pending"))?;
                    queued += 1;
                }
                "moved"
            }
            _ => "dismissed",
        };
        tx.execute(
            "UPDATE suggestions SET resolved = ?2, resolved_at = ?3 WHERE id = ?1",
            params![id, resolved, now],
        )?;
    }
    tx.commit()?;
    Ok(queued)
}

/// Loads suggested folders, as JSON `[{"account", "message_id", "folder", "source", "confidence"}]`.
/// Suggestions for folders that do not exist, or that match the current folder, are skipped.
pub fn import(c: &mut Connection, doc: &Value) -> anyhow::Result<(usize, usize)> {
    let items = doc
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("expected a JSON array"))?;
    let tx = c.transaction()?;
    let now = db::now();
    let (mut added, mut skipped) = (0, 0);
    let mut destinations: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for item in items {
        let text = |k: &str| {
            item.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let (account, folder, source) = (text("account"), text("folder"), text("source"));
        let id = item
            .get("message_id")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        if !destinations.contains_key(&account) {
            destinations.insert(account.clone(), rules::destinations(&tx, &account)?);
        }
        let known = destinations[&account].contains(&folder) && rules::filing_destination(&folder);
        let n = if known && !source.is_empty() {
            tx.execute(
                "INSERT OR IGNORE INTO suggestions (account, digest, folder, source, confidence, created)
                 SELECT account, digest, ?3, ?4, ?5, ?6 FROM filed_messages WHERE id = ?1 AND account = ?2 AND folder != ?3",
                params![id, account, folder, source, item.get("confidence").and_then(Value::as_f64), now],
            )?
        } else {
            0
        };
        if n == 1 { added += 1 } else { skipped += 1 }
    }
    tx.commit()?;
    Ok((added, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviews_decide_what_teaches_the_sorter() {
        let mut c = Connection::open_in_memory().unwrap();
        db::migrate(&mut c).unwrap();
        c.execute_batch("INSERT INTO accounts(name,preset) VALUES ('test','icloud');
            INSERT INTO mailboxes(id,account,name,imap_name,role) VALUES (1,'test','News','News','filed'),(2,'test','Shop','Shop','filed'),(3,'test','Bills','Bills','filed');
            INSERT INTO messages(id,account,mailbox_id,uidvalidity,uid,digest,location,folder,first_seen) VALUES
              (1,'test',1,1,1,'own','News','News',1),(2,'test',1,1,2,'atrium','News','News',1),(3,'test',1,1,3,'mine','News','News',1);
            INSERT INTO decisions(message_id,account,ts,stage,action,dest,apply_state) VALUES
              (1,'test',1,'learned','file','News','done'),(2,'test',1,'llm','file','News','imported');").unwrap();
        let training = |c: &Connection| -> Vec<i64> {
            c.prepare("SELECT id FROM training_messages ORDER BY id")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(training(&c), vec![2, 3]);
        c.execute_batch("INSERT INTO reviews VALUES ('test','own','News','confirmed',2),('test','atrium','News','rejected',2);").unwrap();
        assert_eq!(training(&c), vec![1, 3]);
        let (added, skipped) = import(
            &mut c,
            &serde_json::json!([
                {"account":"test","message_id":3,"folder":"Shop","source":"scan"},
                {"account":"test","message_id":3,"folder":"News","source":"scan"},
                {"account":"test","message_id":3,"folder":"Nowhere","source":"scan"}
            ]),
        )
        .unwrap();
        assert_eq!((added, skipped), (1, 2));
        // Yes only records the answer; the apply pass queues the moves in
        // answer order, so the later answer (Shop) wins over Bills.
        import(&mut c, &serde_json::json!([{"account":"test","message_id":3,"folder":"Bills","source":"scan"}])).unwrap();
        let tx = c.transaction().unwrap();
        decide(&tx, "s", 2, true, 3.0).unwrap();
        decide(&tx, "s", 1, true, 4.0).unwrap();
        tx.commit().unwrap();
        let tx = c.transaction().unwrap();
        forget(&tx, "s", 2, true).unwrap();
        decide(&tx, "s", 2, true, 3.5).unwrap();
        tx.commit().unwrap();
        let pending = |c: &Connection| -> Vec<String> {
            c.prepare("SELECT dest FROM decisions WHERE message_id = 3 AND stage = 'refile' AND apply_state = 'pending'")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert!(pending(&c).is_empty());
        assert_eq!(queue_accepted(&mut c, "test").unwrap(), 2);
        assert_eq!(pending(&c), ["Shop"]);
        assert_eq!(queue_accepted(&mut c, "test").unwrap(), 0);
        // Undo takes back a verdict, but not a Yes whose move is queued.
        let tx = c.transaction().unwrap();
        forget(&tx, "a", 2, false).unwrap();
        assert!(forget(&tx, "s", 1, true).is_err());
        tx.commit().unwrap();
        assert_eq!(training(&c), vec![1, 2, 3]);
    }
}
