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

#[derive(Deserialize, Default)]
struct ReviewQuery {
    account: Option<String>,
    tab: Option<String>,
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

fn stage_origin(stage: &str, state: &str) -> String {
    let origin = if state == "imported" {
        "Atrium"
    } else {
        "this sorter"
    };
    format!("{} ({origin})", stage_label(stage))
}

async fn page(State(app): State<App>, Query(q): Query<ReviewQuery>) -> Page {
    let accounts: Vec<String> = app.accounts.iter().map(|a| a.name.clone()).collect();
    let account = q
        .account
        .filter(|a| accounts.contains(a))
        .or_else(|| accounts.first().cloned())
        .unwrap_or_default();
    let tab = if q.tab.as_deref() == Some("suggested") {
        "suggested"
    } else {
        "automatic"
    };
    let (items, counts, queued) = app
        .db
        .read({
            let account = account.clone();
            move |c| {
                let sql = if tab == "suggested" { SUGGESTED } else { AUTOMATIC };
                let items = rows(c, sql, std::slice::from_ref(&account))?;
                let auto: i64 = c.query_row(&format!("SELECT COUNT(*) FROM ({AUTOMATIC})"), [&account], |r| r.get(0))?;
                let suggested: i64 = c.query_row(&format!("SELECT COUNT(*) FROM ({SUGGESTED})"), [&account], |r| r.get(0))?;
                let queued: i64 = c.query_row(
                    "SELECT COUNT(*) FROM decisions WHERE account = ?1 AND stage = 'refile' AND apply_state = 'pending'",
                    [&account],
                    |r| r.get(0),
                )?;
                Ok((items, (auto, suggested), queued))
            }
        })
        .await?;
    // Groups: automatic by folder and sender domain; suggested by move and sender domain.
    let mut groups: Vec<(String, Vec<&Vec<String>>)> = Vec::new();
    for item in &items {
        let key = if tab == "suggested" {
            format!("{} → {} · {}", item[1], item[2], item[3])
        } else {
            format!(
                "{} · {} · {}",
                item[1],
                item[2],
                stage_origin(&item[6], &item[7])
            )
        };
        match groups.last_mut() {
            Some((k, members)) if *k == key => members.push(item),
            _ => groups.push((key, vec![item])),
        }
    }
    let body = html! {
        form method="get" action="/review" {
            label for="account" { "Account" }
            select id="account" name="account" {
                @for a in &accounts { option value=(a) selected[*a == account] { (a) } }
            }
            input type="hidden" name="tab" value=(tab);
            button type="submit" { "Show" }
        }
        nav aria-label="Review lists" {
            a href={"/review?tab=automatic&account=" (encode(&account))} aria-current=[(tab == "automatic").then_some("page")] {
                "Automatic filings to check (" (counts.0) ")"
            }
            " · "
            a href={"/review?tab=suggested&account=" (encode(&account))} aria-current=[(tab == "suggested").then_some("page")] {
                "Suggested moves (" (counts.1) ")"
            }
        }
        @if queued > 0 { p { (queued) " re-sorts are queued and move on the next pass." } }
        @if tab == "automatic" {
            p { "Mail filed by an automatic stage that you have not checked. Confirmed filings teach the sorter; rejected ones stop teaching it and wait for a later re-sort. Uncheck any message the group's button should not apply to." }
        } @else {
            p { "Folders a model suggests for mail that is already filed. Move queues the move, which runs even in preview mode; Keep confirms the current folder; Dismiss hides the suggestion." }
        }
        @if groups.is_empty() { p { "Nothing to review." } }
        @for (i, (key, members)) in groups.iter().enumerate() {
            form method="post" action="/review/apply" {
                input type="hidden" name="csrf" value=(app.csrf.as_ref());
                input type="hidden" name="account" value=(account);
                input type="hidden" name="tab" value=(tab);
                details {
                    summary { strong { (key) } " — " (members.len()) " message" @if members.len() != 1 { "s" } ": " (subject_text(&members[0][if tab == "suggested" { 5 } else { 4 }])) }
                    div class="table-wrapper" { table {
                        caption { (key) }
                        thead { tr { th scope="col" { "Include" } th scope="col" { "Received" } th scope="col" { "Sender / subject" }
                            @if tab == "suggested" { th scope="col" { "Source" } } } }
                        tbody { @for m in members {
                            @let id = format!("r{i}-{}", m[0]);
                            tr {
                                td { input type="checkbox" id=(id) name="id" value=(m[0]) checked; }
                                td { (when(&m[if tab == "suggested" { 6 } else { 5 }])) }
                                td { label for=(id) { (m[if tab == "suggested" { 4 } else { 3 }]) br; (subject_text(&m[if tab == "suggested" { 5 } else { 4 }])) } }
                                @if tab == "suggested" { td { (m[7]) @if !m[8].is_empty() { " " (m[8]) } } }
                            }
                        } }
                    } }
                }
                @if tab == "suggested" {
                    button type="submit" name="action" value="move" { "Move checked to " (members[0][2]) }
                    button type="submit" name="action" value="keep" { "Keep checked in " (members[0][1]) }
                    button type="submit" name="action" value="dismiss" { "Dismiss checked" }
                } @else {
                    button type="submit" name="action" value="confirm" { "Confirm checked" }
                    button type="submit" name="action" value="reject" { "Reject checked" }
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
    let account = field("account");
    let tab = field("tab");
    let action = field("action");
    let ids: Vec<i64> = form
        .iter()
        .filter(|(k, _)| k == "id")
        .filter_map(|(_, v)| v.parse().ok())
        .collect();
    let result = async {
        anyhow::ensure!(app.accounts.iter().any(|a| a.name == account), "Unknown account.");
        let _mutation = app.db.mutations.lock().await;
        let account = account.clone();
        app.db
            .write(move |c| {
                let tx = c.transaction()?;
                let now = db::now();
                match action.as_str() {
                    "confirm" | "reject" => {
                        let verdict = if action == "confirm" { "confirmed" } else { "rejected" };
                        for id in ids {
                            tx.execute(
                                "INSERT OR REPLACE INTO reviews (account, digest, folder, verdict, ts)
                                 SELECT account, digest, folder, ?3, ?4 FROM filed_messages WHERE id = ?1 AND account = ?2",
                                params![id, account, verdict, now],
                            )?;
                        }
                    }
                    "move" | "keep" | "dismiss" => {
                        let destinations = rules::destinations(&tx, &account)?;
                        for id in ids {
                            let found = tx
                                .query_row(
                                    "SELECT s.folder, m.id, m.folder FROM suggestions s
                                     JOIN filed_messages m ON m.id = (SELECT MAX(c.id) FROM filed_messages c
                                         WHERE c.account = s.account AND c.digest = s.digest)
                                     WHERE s.id = ?1 AND s.account = ?2 AND s.resolved IS NULL",
                                    params![id, account],
                                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)),
                                )
                                .optional()?;
                            let Some((dest, message_id, current)) = found else { continue };
                            let resolved = match action.as_str() {
                                "move" => {
                                    anyhow::ensure!(
                                        destinations.contains(&dest) && rules::filing_destination(&dest),
                                        "{dest} does not exist in {account}."
                                    );
                                    let m = tx.query_row(
                                        &format!("SELECT {} FROM messages m WHERE m.id = ?1", rules::MESSAGE_COLUMNS),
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
                                    "moved"
                                }
                                "keep" => {
                                    tx.execute(
                                        "INSERT OR REPLACE INTO reviews (account, digest, folder, verdict, ts)
                                         SELECT account, digest, folder, 'confirmed', ?2 FROM messages WHERE id = ?1",
                                        params![message_id, now],
                                    )?;
                                    "kept"
                                }
                                _ => "dismissed",
                            };
                            tx.execute(
                                "UPDATE suggestions SET resolved = ?2, resolved_at = ?3 WHERE id = ?1",
                                params![id, resolved, now],
                            )?;
                        }
                    }
                    _ => anyhow::bail!("Unknown action."),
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
            Redirect::to(&format!(
                "/review?tab={}&account={}",
                encode(&tab),
                encode(&account)
            ))
            .into_response()
        }
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Nothing was changed: {e:#}"),
        )
            .into_response(),
    }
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
