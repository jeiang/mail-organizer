//! Checking filing the owner never saw: confirm or reject automatic filings,
//! and act on suggested moves for mail already in a folder.

use super::*;
use axum::Form;
use axum::response::Redirect;
use rusqlite::{OptionalExtension, params};

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/review", get(page))
        .route("/review/apply", axum::routing::post(apply))
        .route("/review.js", get(script))
}

/// The newest live filed copy of each message, filed by an automatic stage and
/// not yet reviewed in that folder.
const AUTOMATIC: &str = "SELECT m.id, m.folder, m.from_domain, m.from_addr, m.subject, m.date_ts, d.stage, d.apply_state
     FROM filed_messages m
     JOIN decisions d ON d.id = (SELECT MAX(x.id) FROM decisions x JOIN messages s ON s.id = x.message_id
         WHERE s.account = m.account AND s.digest = m.digest AND x.dest = m.folder AND x.action = 'file'
         AND x.apply_state IN ('done', 'imported'))
     WHERE m.account = ?1 AND lower(m.folder) != 'misc' AND lower(m.folder) NOT LIKE 'misc/%'
     AND m.id = (SELECT MAX(c.id) FROM filed_messages c WHERE c.account = m.account AND c.digest = m.digest)
     AND d.stage NOT IN ('manual', 'refile', 'operator', 'retention')
     AND NOT EXISTS (SELECT 1 FROM reviews r WHERE r.account = m.account AND r.digest = m.digest AND r.folder = m.folder)
     ORDER BY m.folder, m.from_domain, m.date_ts DESC";

/// Open, unanswered suggestions whose message is still filed somewhere else and has nothing queued.
const SUGGESTED: &str = "SELECT s.id, m.folder, s.folder, m.from_domain, m.from_addr, m.subject, m.date_ts, s.source, s.confidence
     FROM suggestions s
     JOIN filed_messages m ON m.id = (SELECT MAX(c.id) FROM filed_messages c WHERE c.account = s.account AND c.digest = s.digest)
     WHERE s.account = ?1 AND s.resolved IS NULL AND s.accepted IS NULL AND m.folder != s.folder
     AND NOT EXISTS (SELECT 1 FROM decisions d WHERE d.message_id = m.id AND d.apply_state = 'pending')
     ORDER BY m.folder, s.folder, m.from_domain, m.date_ts DESC";

/// Rows shown at once; answered rows drop out and the next ones move up.
const LIMIT: usize = 50;

struct Item {
    /// `s` for a suggested move, `a` for an automatic filing.
    kind: &'static str,
    id: String,
    account: String,
    from: String,
    /// The suggested folder; none for an automatic filing.
    to: Option<String>,
    sender: String,
    subject: String,
}

async fn page(State(app): State<App>) -> Page {
    let accounts: Vec<String> = app.accounts.iter().map(|a| a.name.clone()).collect();
    let many = accounts.len() > 1;
    let (items, total) = app
        .db
        .read(move |c| {
            let (mut items, mut total) = (Vec::new(), 0);
            for (kind, sql) in [("s", SUGGESTED), ("a", AUTOMATIC)] {
                for account in &accounts {
                    for mut r in rows(c, sql, std::slice::from_ref(account))? {
                        total += 1;
                        if items.len() == LIMIT {
                            continue;
                        }
                        let suggested = kind == "s";
                        let take = |r: &mut Vec<String>, i: usize| std::mem::take(&mut r[i]);
                        items.push(Item {
                            kind,
                            id: take(&mut r, 0),
                            account: account.clone(),
                            from: take(&mut r, 1),
                            to: suggested.then(|| take(&mut r, 2)),
                            sender: take(&mut r, if suggested { 4 } else { 3 }),
                            subject: take(&mut r, if suggested { 5 } else { 4 }),
                        });
                    }
                }
            }
            Ok((items, total))
        })
        .await?;
    let body = html! {
        p { "Yes moves the message to the bold folder, or confirms it is filed right. No leaves it where it is; a wrong filing stops teaching the sorter. Tick several rows (shift-click selects a range) to answer them together." }
        p { span id="review-total" { (total) } " to check" @if total > items.len() { ", showing " (items.len()) " at a time" } "." }
        p id="review-status" role="status" {}
        @if items.is_empty() {
            p { "Nothing to review." }
        } @else {
            form class="review-form" method="post" action="/review/apply" {
                input type="hidden" name="csrf" value=(app.csrf.as_ref());
                div class="choice" {
                    button type="submit" name="batch" value="yes" { "Yes to selected" }
                    button type="submit" name="batch" value="no" { "No to selected" }
                }
                table class="review" {
                    thead { tr {
                        th scope="col" { input type="checkbox" id="select-all" aria-label="Select all"; }
                        th scope="col" { "Folder" } th scope="col" { "From" } th scope="col" { "Subject" } th scope="col" { "Right?" }
                    } }
                    tbody { @for m in &items {
                        @let subject = subject_text(&m.subject);
                        @let key = format!("{}:{}", m.kind, m.id);
                        tr {
                            td { input type="checkbox" name="sel" value=(key) aria-label={"Select: " (subject)}; }
                            td {
                                @if many { (m.account) ": " }
                                @match &m.to {
                                    Some(to) => { (m.from) " → " strong { (to) } }
                                    None => { strong { (m.from) } }
                                }
                            }
                            td { (m.sender) }
                            td { (subject) }
                            td class="choice" {
                                button type="submit" name="pick" value={"yes:" (key)} aria-label={"Yes: " (subject)} { "Yes" }
                                button type="submit" name="pick" value={"no:" (key)} aria-label={"No: " (subject)} { "No" }
                            }
                        }
                    } }
                }
            }
            script type="module" src="/review.js" {}
        }
    };
    layout(&app.db, "Review filing", body).await
}

/// Answers without a page load: removes answered rows, keeps focus on the next row,
/// and fetches the next batch once the list is empty.
async fn script() -> impl IntoResponse {
    (
        [("content-type", "text/javascript; charset=utf-8")],
        r#"
const form = document.querySelector('form.review-form');
const status = document.getElementById('review-status');
const total = document.getElementById('review-total');
const boxes = () => [...form.querySelectorAll('input[name=sel]')];
let last;
form.addEventListener('change', (e) => {
  if (e.target.id === 'select-all') boxes().forEach((b) => { b.checked = e.target.checked; });
});
form.addEventListener('click', (e) => {
  const box = e.target;
  if (box.name !== 'sel') return;
  if (e.shiftKey && last && last.isConnected) {
    const list = boxes();
    const [i, j] = [list.indexOf(last), list.indexOf(box)].sort((x, y) => x - y);
    list.slice(i, j + 1).forEach((b) => { b.checked = box.checked; });
  }
  last = box;
});
async function refill() {
  const doc = new DOMParser().parseFromString(await (await fetch('/review')).text(), 'text/html');
  total.textContent = doc.getElementById('review-total')?.textContent ?? '0';
  const fresh = doc.querySelector('form.review-form tbody');
  if (fresh) form.querySelector('tbody').replaceWith(fresh);
  else form.replaceWith(Object.assign(document.createElement('p'), { textContent: 'Nothing to review.' }));
  form.querySelector('#select-all')?.focus();
}
form.addEventListener('submit', async (e) => {
  e.preventDefault();
  const button = e.submitter;
  const batch = button?.name === 'batch';
  const rows = batch ? boxes().filter((b) => b.checked).map((b) => b.closest('tr')) : [button.closest('tr')];
  if (!rows.length) { status.textContent = 'Select at least one message.'; return; }
  const answer = button.value.split(':')[0];
  const data = new URLSearchParams(new FormData(form, button));
  data.append('js', '1');
  rows.forEach((r) => r.setAttribute('aria-busy', 'true'));
  try {
    const response = await fetch(form.action, { method: 'POST', body: data });
    if (!response.ok) throw new Error(await response.text());
    let next = rows.at(-1).nextElementSibling;
    while (next && rows.includes(next)) next = next.nextElementSibling;
    rows.forEach((r) => r.remove());
    total.textContent = String(Math.max(0, Number(total.textContent) - rows.length));
    status.textContent = (answer === 'yes' ? 'Yes' : 'No') + ' to ' + rows.length + (rows.length === 1 ? ' message.' : ' messages.');
    const all = form.querySelector('#select-all');
    if (all) all.checked = false;
    if (!form.querySelector('tbody tr')) await refill();
    else if (!batch) next?.querySelector('button[value^="' + answer + ':"]')?.focus();
  } catch (err) {
    rows.forEach((r) => r.removeAttribute('aria-busy'));
    status.textContent = err.message;
  }
});
"#,
    )
}

async fn apply(State(app): State<App>, Form(form): Form<Vec<(String, String)>>) -> Response {
    let field = |k: &str| {
        form.iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    if !valid_csrf(&app, &field("csrf")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // A row button sends `pick=answer:kind:id`; the batch buttons send `batch=answer` with the ticked `sel=kind:id`.
    let batch = field("batch");
    let picks: Vec<String> = if batch.is_empty() {
        vec![field("pick")]
    } else {
        form.iter()
            .filter(|(k, _)| k == "sel")
            .map(|(_, v)| format!("{batch}:{v}"))
            .collect()
    };
    let result = async {
        let answers = picks
            .iter()
            .map(|pick| {
                let mut parts = pick.splitn(3, ':');
                let answer = parts.next().unwrap_or_default();
                let kind = parts.next().unwrap_or_default().to_owned();
                let id = parts.next().and_then(|v| v.parse::<i64>().ok());
                match (answer, id) {
                    ("yes" | "no", Some(id)) => Ok((kind, id, answer == "yes")),
                    _ => anyhow::bail!("Unknown answer."),
                }
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        anyhow::ensure!(!answers.is_empty(), "Select at least one message.");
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
            .await
    }
    .await;
    match result {
        Ok(()) => {
            app.db.refresh.send_replace(());
            if field("js").is_empty() {
                Redirect::to("/review").into_response()
            } else {
                StatusCode::NO_CONTENT.into_response()
            }
        }
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Nothing was changed: {e:#}"),
        )
            .into_response(),
    }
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
    }
}
