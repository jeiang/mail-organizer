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

/// Open suggestions whose message is still filed somewhere else and has nothing queued.
const SUGGESTED: &str = "SELECT s.id, m.folder, s.folder, m.from_domain, m.from_addr, m.subject, m.date_ts, s.source, s.confidence
     FROM suggestions s
     JOIN filed_messages m ON m.id = (SELECT MAX(c.id) FROM filed_messages c WHERE c.account = s.account AND c.digest = s.digest)
     WHERE s.account = ?1 AND s.resolved IS NULL AND m.folder != s.folder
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
        p { "Yes moves the message to the bold folder, or confirms it is filed right. No leaves it where it is; a wrong filing stops teaching the sorter." }
        p { (total) " to check" @if total > items.len() { ", showing the first " (items.len()) } "." }
        @if !items.is_empty() {
            form method="post" action="/review/apply" {
                input type="hidden" name="csrf" value=(app.csrf.as_ref());
                table class="review" {
                    thead { tr { th scope="col" { "Folder" } th scope="col" { "From" } th scope="col" { "Subject" } th scope="col" { "Right?" } } }
                    tbody { @for (i, m) in items.iter().enumerate() {
                        @let next = items.get(i + 1).map(|n| format!("{}{}", n.kind, n.id)).unwrap_or_default();
                        @let subject = subject_text(&m.subject);
                        tr id={"r-" (m.kind) (m.id)} {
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
                                button type="submit" name="pick" value={"yes:" (m.kind) ":" (m.id) ":" (next)} aria-label={"Yes: " (subject)} { "Yes" }
                                button type="submit" name="pick" value={"no:" (m.kind) ":" (m.id) ":" (next)} aria-label={"No: " (subject)} { "No" }
                            }
                        }
                    } }
                }
            }
        }
    };
    layout(&app.db, "Review filing", body).await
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
    let pick = field("pick");
    let mut parts = pick.splitn(4, ':');
    let (answer, kind, id, next) = (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default().to_owned(),
        parts.next().and_then(|v| v.parse::<i64>().ok()),
        parts.next().unwrap_or_default(),
    );
    let yes = answer == "yes";
    let result = async {
        let id = id.ok_or_else(|| anyhow::anyhow!("Unknown message."))?;
        anyhow::ensure!(yes || answer == "no", "Unknown answer.");
        let _mutation = app.db.mutations.lock().await;
        app.db
            .write(move |c| {
                let tx = c.transaction()?;
                decide(&tx, &kind, id, yes, db::now())?;
                tx.commit()?;
                Ok(())
            })
            .await
    }
    .await;
    match result {
        Ok(()) => {
            app.db.refresh.send_replace(());
            let anchor = if !next.is_empty() && next.chars().all(|ch| ch.is_ascii_alphanumeric()) {
                format!("#r-{next}")
            } else {
                String::new()
            };
            Redirect::to(&format!("/review{anchor}")).into_response()
        }
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Nothing was changed: {e:#}"),
        )
            .into_response(),
    }
}

/// Records one answer: for an automatic filing (`a`, a message id), whether its folder is right;
/// for a suggestion (`s`, a suggestion id), whether to queue the move.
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
    let found = tx
        .query_row(
            "SELECT s.account, s.folder, m.id, m.folder FROM suggestions s
             JOIN filed_messages m ON m.id = (SELECT MAX(c.id) FROM filed_messages c
                 WHERE c.account = s.account AND c.digest = s.digest)
             WHERE s.id = ?1 AND s.resolved IS NULL",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((account, dest, message_id, current)) = found else {
        return Ok(());
    };
    let resolved = if yes {
        anyhow::ensure!(
            rules::destinations(tx, &account)?.contains(&dest) && rules::filing_destination(&dest),
            "{dest} does not exist in {account}."
        );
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
        crate::router::record(tx, &m, &d, now, Some("pending"))?;
        "moved"
    } else {
        "dismissed"
    };
    tx.execute(
        "UPDATE suggestions SET resolved = ?2, resolved_at = ?3 WHERE id = ?1",
        params![id, resolved, now],
    )?;
    Ok(())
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
            INSERT INTO mailboxes(id,account,name,imap_name,role) VALUES (1,'test','News','News','filed'),(2,'test','Shop','Shop','filed');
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
    }
}
