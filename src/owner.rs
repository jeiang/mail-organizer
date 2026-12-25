//! What the owner decides: moves made on the page, answers under Check filing,
//! and the suggested moves those answers accept.

use anyhow::{Context as _, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

use crate::apply::{self, MANUAL, REFILE};
use crate::config::Account;
use crate::db::{self, Db};
use crate::imap::Imap;
use crate::router::{self, Decision};
use crate::rules::{self, MESSAGE_COLUMNS, Message};
use crate::sync;

/// Files mail in the folder the owner picked, from the inbox or from the folder
/// it is in; with `inbox`, only from the inbox. `create` makes the folder first.
/// The move runs at once on a connection of its own, so the page shows it before
/// the watcher's next pass, which retries what could not be tried now. Returns
/// why, when nothing moved.
pub async fn file(
    db: &Db,
    accounts: &[Account],
    ids: &[i64],
    folder: &str,
    create: bool,
    inbox: bool,
) -> Result<Option<String>> {
    ensure!(
        rules::filing_destination(folder),
        "{folder:?} is not a folder the sorter can file into."
    );
    let (folder, ids) = (folder.to_owned(), ids.to_vec());
    let chosen = ids.clone();
    let name = db.read(move |c| account_of(c, &chosen, inbox)).await?;
    let account = accounts
        .iter()
        .find(|a| a.name == name)
        .context("Unknown account.")?;
    if create {
        sync::create_folder(account, &folder).await?;
    }
    // Held across the apply, so the watcher cannot move the same mail too.
    let _mutation = db.mutations.write().await;
    let queued = db
        .write(move |c| queue_all(c, &name, &ids, &folder, create))
        .await?;
    if queued.is_empty() {
        return Ok(None);
    }
    let applied = async {
        let mut imap = Imap::connect(account).await?;
        let out =
            apply::apply_locked(db, &mut imap, account, queued.len(), None, Some(&queued)).await;
        imap.logout().await;
        out
    }
    .await;
    match applied {
        Ok(out) if out.applied == 0 => db.read(move |c| refusal(c, &queued)).await.map(Some),
        Ok(_) => Ok(None),
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "applying now failed; the next pass will"
            );
            Ok(None)
        }
    }
}

/// The one account all of `ids` are in.
fn account_of(c: &Connection, ids: &[i64], inbox: bool) -> Result<String> {
    let mut names: Vec<String> = c
        .prepare(
            "SELECT DISTINCT account FROM messages WHERE id IN (SELECT value FROM json_each(?1)) \
             AND gone_at IS NULL AND sent = 0 AND (in_inbox = 1 OR NOT ?2)",
        )?
        .query_map(params![serde_json::to_string(ids)?, inbox], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    match (names.pop(), names.is_empty()) {
        (Some(name), true) => Ok(name),
        (Some(_), false) => bail!("Those messages are in different accounts."),
        (None, _) if inbox => bail!("This message is no longer in the inbox."),
        (None, _) => bail!("Those messages are gone."),
    }
}

/// Queues one filing per message, all or none, and returns the decisions.
fn queue_all(
    c: &mut Connection,
    account: &str,
    ids: &[i64],
    folder: &str,
    create: bool,
) -> Result<Vec<i64>> {
    ensure!(
        create || rules::destinations(c, account)?.iter().any(|f| f == folder),
        "{folder} does not exist in {account}."
    );
    let now = db::now();
    let tx = c.transaction()?;
    let mut queued = Vec::new();
    for id in ids {
        queued.extend(queue(&tx, *id, folder, now)?);
    }
    tx.commit()?;
    Ok(queued)
}

/// Queues the owner's filing of one message in place of anything pending for it:
/// a move from the inbox, or a re-sort recorded with the folder it leaves. None
/// when the message is gone or already there.
fn queue(c: &Connection, id: i64, folder: &str, now: f64) -> Result<Option<i64>> {
    let found = c
        .query_row(
            "SELECT in_inbox, COALESCE(folder, '') FROM messages \
             WHERE id = ?1 AND gone_at IS NULL AND sent = 0",
            [id],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((in_inbox, from)) = found.filter(|(inbox, from)| *inbox || from != folder) else {
        return Ok(None);
    };
    let m = c.query_row(
        &format!("SELECT {MESSAGE_COLUMNS} FROM messages m WHERE m.id = ?1"),
        [id],
        Message::from_row,
    )?;
    c.execute(
        "UPDATE decisions SET apply_state = 'skipped', apply_error = 'superseded' \
         WHERE message_id = ?1 AND apply_state = 'pending'",
        [id],
    )?;
    let d = Decision {
        stage: if in_inbox { MANUAL } else { REFILE },
        action: "file",
        dest: Some(folder.to_owned()),
        key: None,
        confidence: None,
        // A Gmail message with several labels has no folder to leave.
        detail: if in_inbox || from.is_empty() {
            json!({})
        } else {
            json!({ "from": from })
        },
    };
    router::record(c, &m, &d, now, Some("pending")).map(Some)
}

/// Why queued moves were left where they were, as the guard or the server recorded it.
fn refusal(c: &Connection, ids: &[i64]) -> Result<String> {
    let error: Option<String> = c
        .query_row(
            "SELECT COALESCE(apply_error, '') FROM decisions \
             WHERE id IN (SELECT value FROM json_each(?1)) \
             AND apply_state IN ('skipped', 'failed') ORDER BY id LIMIT 1",
            [serde_json::to_string(ids)?],
            |r| r.get(0),
        )
        .optional()?;
    Ok(apply::explain(&error.unwrap_or_default()).to_owned())
}

/// Queues a failed move again, unless a later decision replaced it.
pub fn retry(c: &Connection, decision: i64) -> Result<()> {
    c.execute(
        "UPDATE decisions SET apply_state = 'pending', apply_error = NULL WHERE id = ?1 AND apply_state = 'failed' \
         AND id = (SELECT MAX(d.id) FROM decisions d WHERE d.message_id = decisions.message_id) \
         AND EXISTS (SELECT 1 FROM messages m WHERE m.id = decisions.message_id AND m.gone_at IS NULL)",
        [decision],
    )?;
    Ok(())
}

/// Offers to move a filed message to `folder` under Check filing. False when it
/// is there already, that was offered or marked wrong before, or the folder does
/// not exist.
pub fn suggest(
    c: &Connection,
    id: i64,
    folder: &str,
    source: &str,
    confidence: Option<f64>,
) -> Result<bool> {
    let account: Option<String> = c
        .query_row(
            "SELECT account FROM filed_messages WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(account) = account else {
        return Ok(false);
    };
    if !rules::destinations(c, &account)?
        .iter()
        .any(|f| f == folder)
    {
        return Ok(false);
    }
    let added = c.execute(
        "INSERT OR IGNORE INTO suggestions (account, digest, folder, source, confidence, created) \
         SELECT account, digest, ?2, ?3, ?4, ?5 FROM filed_messages f WHERE id = ?1 AND folder != ?2 \
         AND NOT EXISTS (SELECT 1 FROM reviews r WHERE r.account = f.account AND r.digest = f.digest \
             AND r.folder = ?2 AND r.verdict = 'rejected')",
        params![id, folder, source, confidence, db::now()],
    )?;
    Ok(added == 1)
}

/// Records one answer: for an automatic filing (`a`, a message id), whether its folder is right;
/// for a suggestion (`s`, a suggestion id), whether to move it, which the next apply pass queues.
pub fn decide(c: &Connection, kind: &str, id: i64, yes: bool, now: f64) -> Result<()> {
    if kind == "a" {
        c.execute(
            "INSERT OR REPLACE INTO reviews (account, digest, folder, verdict, ts)
             SELECT account, digest, folder, ?2, ?3 FROM filed_messages WHERE id = ?1",
            params![id, if yes { "confirmed" } else { "rejected" }, now],
        )?;
        return Ok(());
    }
    ensure!(kind == "s", "Unknown kind.");
    if yes {
        let found = c
            .query_row(
                "SELECT account, folder FROM suggestions WHERE id = ?1 AND resolved IS NULL",
                [id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((account, dest)) = found else {
            return Ok(());
        };
        ensure!(
            rules::destinations(c, &account)?.contains(&dest) && rules::filing_destination(&dest),
            "{dest} does not exist in {account}."
        );
        c.execute(
            "UPDATE suggestions SET accepted = ?2 WHERE id = ?1 AND resolved IS NULL",
            params![id, now],
        )?;
    } else {
        c.execute(
            "UPDATE suggestions SET resolved = 'dismissed', resolved_at = ?2 WHERE id = ?1 AND resolved IS NULL",
            params![id, now],
        )?;
    }
    Ok(())
}

/// Reverses one `decide`.
pub fn forget(c: &Connection, kind: &str, id: i64, yes: bool) -> Result<()> {
    if kind == "a" {
        c.execute(
            "DELETE FROM reviews WHERE EXISTS (SELECT 1 FROM filed_messages f WHERE f.id = ?1
             AND f.account = reviews.account AND f.digest = reviews.digest AND f.folder = reviews.folder)",
            [id],
        )?;
    } else if yes {
        let n = c.execute(
            "UPDATE suggestions SET accepted = NULL WHERE id = ?1 AND resolved IS NULL",
            [id],
        )?;
        ensure!(
            n == 1,
            "the move is already moving; move it back from its folder"
        );
    } else {
        c.execute(
            "UPDATE suggestions SET resolved = NULL, resolved_at = NULL WHERE id = ?1 AND resolved = 'dismissed'",
            [id],
        )?;
    }
    Ok(())
}

/// Queues the move of each suggestion of `account` answered Yes, in answer order
/// so the latest wins. A suggestion whose message is gone or whose folder no
/// longer exists is dismissed. Run under the apply lock.
pub fn queue_accepted(c: &mut Connection, account: &str) -> Result<usize> {
    let tx = c.transaction()?;
    let now = db::now();
    let accepted: Vec<(i64, String, Option<i64>)> = tx
        .prepare(
            "SELECT s.id, s.folder, m.id FROM suggestions s
             LEFT JOIN filed_messages m ON m.id = (SELECT MAX(c.id) FROM filed_messages c
                 WHERE c.account = s.account AND c.digest = s.digest)
             WHERE s.account = ?1 AND s.accepted IS NOT NULL AND s.resolved IS NULL
             ORDER BY s.accepted, s.id",
        )?
        .query_map([account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let destinations = rules::destinations(&tx, account)?;
    let mut queued = 0;
    for (id, folder, message) in accepted {
        let resolved = match message.filter(|_| destinations.contains(&folder)) {
            Some(message) => {
                queued += usize::from(queue(&tx, message, &folder, now)?.is_some());
                "moved"
            }
            None => "dismissed",
        };
        tx.execute(
            "UPDATE suggestions SET resolved = ?2, resolved_at = ?3 WHERE id = ?1",
            params![id, resolved, now],
        )?;
    }
    tx.commit()?;
    Ok(queued)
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
        assert!(suggest(&c, 3, "Shop", "scan", None).unwrap());
        assert!(!suggest(&c, 3, "News", "scan", None).unwrap());
        assert!(!suggest(&c, 3, "Nowhere", "scan", None).unwrap());
        // Yes only records the answer; the apply pass queues the moves in
        // answer order, so the later answer (Shop) wins over Bills.
        suggest(&c, 3, "Bills", "scan", None).unwrap();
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

    #[test]
    fn owners_move_is_a_resort_from_where_the_mail_is() {
        let mut c = Connection::open_in_memory().unwrap();
        db::migrate(&mut c).unwrap();
        c.execute_batch(
            "INSERT INTO accounts(name,preset) VALUES ('test','gmail');
            INSERT INTO mailboxes(id,account,name,imap_name,role) VALUES
              (1,'test','Alerts','Alerts','filed'),(2,'test','Marketing','Marketing','filed'),
              (3,'test','INBOX','INBOX','inbox');
            INSERT INTO messages(id,account,mailbox_id,uidvalidity,uid,digest,folder,in_inbox,first_seen) VALUES
              (1,'test',1,1,1,'a','Alerts',0,1),(2,'test',1,1,2,'b','Alerts',0,1),
              (3,'test',3,1,3,'c','Marketing',1,1);
            INSERT INTO decisions(message_id,account,ts,stage,action,dest,apply_state) VALUES
              (1,'test',1,'learned','file','Marketing','pending');",
        )
        .unwrap();
        let queued = queue_all(&mut c, "test", &[1, 3], "Marketing", false).unwrap();
        assert_eq!(queued.len(), 2);
        let rows = |c: &Connection| -> Vec<(i64, String, Option<String>)> {
            c.prepare(
                "SELECT message_id, stage, json_extract(detail, '$.from') FROM decisions \
                 WHERE apply_state = 'pending' ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        assert_eq!(
            rows(&c),
            [
                (1, "refile".into(), Some("Alerts".into())),
                (3, "manual".into(), None)
            ]
        );
        // The filing it replaces is superseded, and mail already in that folder stays put.
        let superseded: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM decisions WHERE message_id = 1 AND apply_error = 'superseded'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(superseded, 1);
        assert!(
            queue_all(&mut c, "test", &[2], "Alerts", false)
                .unwrap()
                .is_empty()
        );
        assert!(queue_all(&mut c, "test", &[1], "Nowhere", false).is_err());
    }
}
