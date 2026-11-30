//! Renaming and merging folders on the server, together with every stored
//! reference to them: rules, decisions, reviews, suggestions and the index.

use std::fmt::Write as _;

use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, params};

use crate::config::{Account, Preset};
use crate::db::{self, Db};
use crate::imap::{self, Imap};
use crate::{rules, utf7};

const BATCH: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// RENAME, children included.
    Rename,
    /// A case-only rename, through a temporary name for servers that fold case.
    CaseRename,
    /// The destination exists: move every message, then delete the old folder.
    Merge,
    /// The server already shows the change; only stored references remain.
    References,
    /// A case rename stopped at its temporary name.
    CaseResume,
}

/// `name` is `folder` or inside it.
fn within(name: &str, folder: &str) -> bool {
    name == folder
        || name
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn renamed(name: &str, from: &str, to: &str) -> String {
    format!("{to}{}", &name[from.len()..])
}

/// SQL true when `col` is folder ?2 or inside it.
fn matches(col: &str) -> String {
    format!("({col} = ?2 OR substr({col}, 1, length(?2) + 1) = ?2 || '/')")
}

/// What the move changes in the database, before it runs.
fn references(c: &Connection, account: &str, from: &str) -> Result<String> {
    let count = |sql: String| -> Result<i64> {
        Ok(c.query_row(&sql, params![account, from], |r| r.get(0))?)
    };
    let live = count(format!(
        "SELECT COUNT(*) FROM messages WHERE account = ?1 AND gone_at IS NULL AND {}",
        matches("folder")
    ))?;
    let rules = count(format!(
        "SELECT COUNT(*) FROM rules WHERE account = ?1 AND {}",
        matches("dest")
    ))?;
    let global = count(format!(
        "SELECT COUNT(*) FROM rules WHERE account IS NULL AND ?1 = ?1 AND {}",
        matches("dest")
    ))?;
    let decisions = count(format!(
        "SELECT COUNT(*) FROM decisions WHERE account = ?1 AND {}",
        matches("dest")
    ))?;
    let pending = count(format!(
        "SELECT COUNT(*) FROM decisions WHERE account = ?1 AND apply_state = 'pending' AND {}",
        matches("dest")
    ))?;
    let reviews = count(format!(
        "SELECT COUNT(*) FROM reviews WHERE account = ?1 AND {}",
        matches("folder")
    ))?;
    let open = count(format!(
        "SELECT COUNT(*) FROM suggestions WHERE account = ?1 AND resolved IS NULL AND {}",
        matches("folder")
    ))?;
    let mut out = format!(
        "  indexed messages: {live}; rules: {rules}; decisions: {decisions} ({pending} queued); reviews: {reviews}; open suggestions: {open}"
    );
    if global > 0 {
        let _ = write!(
            out,
            "\n  {global} rule(s) for every account also name it and are left unchanged"
        );
    }
    Ok(out)
}

/// Live indexed messages filed in exactly `from`.
fn indexed(c: &Connection, account: &str, from: &str) -> Result<usize> {
    Ok(c.query_row(
        "SELECT COUNT(*) FROM messages WHERE account = ?1 AND gone_at IS NULL AND sent = 0 AND folder = ?2",
        params![account, from],
        |r| r.get(0),
    )?)
}

/// Points every stored reference to `from` (and folders inside it) at `to`.
/// Mailbox rows keep their UIDs only after a server RENAME (`renamed_boxes`);
/// after a merge or a retry the next sync retires them and indexes the destination.
fn rewrite(
    c: &mut Connection,
    account: &str,
    from: &str,
    to: &str,
    renamed_boxes: bool,
) -> Result<()> {
    let tx = c.transaction()?;
    let set = |col: &str| format!("{col} = ?3 || substr({col}, length(?2) + 1)");
    for (verb, table, col) in [
        ("UPDATE", "rules", "dest"),
        ("UPDATE", "route_nodes", "folder"),
        ("UPDATE", "decisions", "dest"),
        ("UPDATE", "messages", "folder"),
        ("UPDATE OR REPLACE", "reviews", "folder"),
        ("UPDATE OR IGNORE", "suggestions", "folder"),
    ] {
        tx.execute(
            &format!(
                "{verb} {table} SET {} WHERE account = ?1 AND {}",
                set(col),
                matches(col)
            ),
            params![account, from, to],
        )?;
    }
    // Open suggestions that collided with one for the destination.
    tx.execute(
        &format!(
            "DELETE FROM suggestions WHERE account = ?1 AND resolved IS NULL AND {}",
            matches("folder")
        ),
        params![account, from],
    )?;
    let boxes: Vec<(i64, String)> = tx
        .prepare(&format!(
            "SELECT id, name FROM mailboxes WHERE account = ?1 AND {}",
            matches("name")
        ))?
        .query_map(params![account, from], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, name) in boxes {
        let name = renamed(&name, from, to);
        let taken: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM mailboxes WHERE account = ?1 AND name = ?2)",
            params![account, name],
            |r| r.get(0),
        )?;
        if renamed_boxes && !taken {
            tx.execute(
                "UPDATE mailboxes SET name = ?2, imap_name = ?3 WHERE id = ?1",
                params![id, name, utf7::encode(&name)],
            )?;
            tx.execute(
                "UPDATE messages SET location = ?2 WHERE mailbox_id = ?1",
                params![id, name],
            )?;
        }
    }
    // Gmail derives folder and location from labels; sync skips messages whose
    // stored labels already match the server, so derive them here too.
    let labelled: Vec<(i64, String, String)> = tx
        .prepare("SELECT id, flags, labels FROM messages WHERE account = ?1 AND gone_at IS NULL AND instr(labels, ?2) > 0")?
        .query_map(params![account, serde_json::to_string(from)?.trim_end_matches('"')], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, flags, labels) in labelled {
        let labels = rename_all(serde_json::from_str(&labels)?, from, to);
        let flags: Vec<String> = serde_json::from_str(&flags)?;
        let state = crate::sync::message_state(Preset::Gmail, "allmail", "", &flags, &labels);
        tx.execute(
            "UPDATE messages SET labels = ?2, location = ?3, folder = ?4 WHERE id = ?1",
            params![id, state.labels, state.location, state.folder],
        )?;
    }
    let key = format!("folders:{account}");
    if let Some(value) = db::get_state(&tx, &key)? {
        let folders = rename_all(serde_json::from_str(&value)?, from, to);
        db::set_state(&tx, &key, &serde_json::to_string(&folders)?)?;
    }
    tx.commit()?;
    Ok(())
}

fn rename_all(names: Vec<String>, from: &str, to: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let name = if within(&name, from) {
            renamed(&name, from, to)
        } else {
            name
        };
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Moves folder `from` to `to` on the server and in the database. Without
/// `apply` it only reports what it would do.
pub async fn move_folder(
    db: &Db,
    account: &Account,
    from: &str,
    to: &str,
    apply: bool,
) -> Result<String> {
    ensure!(
        rules::filing_destination(to),
        "{to:?} is not a folder the sorter can file into"
    );
    ensure!(from != to, "the names are the same");
    ensure!(!within(to, from), "{to} is inside {from}");
    let mut imap = Imap::connect(account).await?;
    let result = run(db, &mut imap, account, from, to, apply).await;
    imap.logout().await;
    result
}

async fn run(
    db: &Db,
    imap: &mut Imap,
    account: &Account,
    from: &str,
    to: &str,
    apply: bool,
) -> Result<String> {
    let listed = imap.list().await?;
    let exists = |n: &str| listed.iter().any(|m| m.name == n);
    let children: Vec<&str> = listed
        .iter()
        .map(|m| m.name.as_str())
        .filter(|n| *n != from && within(n, from))
        .collect();
    let gmail = account.preset == Preset::Gmail;
    let temporary = format!("{to}.mo-rename");
    let kind = if !exists(from) {
        if exists(to) {
            Kind::References
        } else if from.eq_ignore_ascii_case(to) && exists(&temporary) {
            Kind::CaseResume
        } else {
            bail!("{from} does not exist in {}", account.name);
        }
    } else if from.eq_ignore_ascii_case(to) {
        Kind::CaseRename
    } else if exists(to) {
        ensure!(
            children.is_empty(),
            "{from} has folders inside it ({}); move them first",
            children.join(", ")
        );
        Kind::Merge
    } else {
        if let Some(m) = listed.iter().find(|m| m.name.eq_ignore_ascii_case(to)) {
            bail!(
                "{} exists with different case; move that folder instead",
                m.name
            );
        }
        Kind::Rename
    };
    // Mail to move in a merge, found on the server rather than in the index.
    // Gmail ignores removing the selected label, so labels change from All Mail;
    // its label search takes the plain name, which must find all of the label's mail.
    let mut uids = Vec::new();
    let imap_name = |n: &str| {
        listed
            .iter()
            .find(|m| m.name == n)
            .map(|m| m.imap_name.clone())
            .unwrap_or_default()
    };
    let all_mail = listed
        .iter()
        .find(|m| m.flags.iter().any(|f| f.eq_ignore_ascii_case("\\All")))
        .map(|m| m.imap_name.clone());
    if kind == Kind::Merge {
        imap.select(&imap_name(from)).await?;
        uids = imap.uid_search("ALL").await?;
        if gmail {
            let in_label = uids.len();
            imap.select(all_mail.as_deref().unwrap_or("[Gmail]/All Mail"))
                .await?;
            uids = imap
                .uid_search(&format!("X-GM-LABELS {}", imap::quote(from)))
                .await?;
            ensure!(
                uids.len() == in_label,
                "{from} holds {in_label} message(s) but All Mail finds {} with that label; move them by hand",
                uids.len()
            );
        }
    }
    let (name, f) = (account.name.clone(), from.to_owned());
    let (refs, indexed) = db
        .read(move |c| Ok((references(c, &name, &f)?, indexed(c, &name, &f)?)))
        .await?;
    ensure!(
        kind != Kind::Merge || uids.len() >= indexed,
        "the server shows {} message(s) in {from} but the index has {indexed}; let a sync finish and run again",
        uids.len()
    );
    let mut report = match kind {
        Kind::Rename => format!("{}: rename {from} → {to}", account.name),
        Kind::CaseRename => format!(
            "{}: rename {from} → {to} (case only, through a temporary name)",
            account.name
        ),
        Kind::Merge => format!(
            "{}: merge {from} into {to}: {} {} message(s), then delete {from}",
            account.name,
            if gmail { "relabel" } else { "move" },
            uids.len()
        ),
        Kind::References => format!(
            "{}: {from} is already gone and {to} exists; update stored references",
            account.name
        ),
        Kind::CaseResume => format!(
            "{}: finish renaming {temporary} → {to}, then point {from} references at it",
            account.name
        ),
    };
    if !children.is_empty() && kind != Kind::Merge {
        let _ = write!(report, "\n  also renames {}", children.join(", "));
    }
    let _ = write!(report, "\n{refs}");
    if !apply {
        report.push_str("\n  preview only; run again with --apply");
        return Ok(report);
    }
    match kind {
        Kind::Rename => imap.rename(from, to).await?,
        Kind::CaseRename => {
            imap.rename(from, &temporary).await?;
            imap.rename(&temporary, to).await?;
        }
        Kind::CaseResume => imap.rename(&temporary, to).await?,
        Kind::Merge => {
            for chunk in uids.chunks(BATCH) {
                if gmail {
                    imap.store_labels(chunk, true, &[to]).await?;
                    imap.store_labels(chunk, false, &[from]).await?;
                } else {
                    imap.uid_move(chunk, &imap_name(to)).await?;
                }
            }
            imap.select(&imap_name(from)).await?;
            let left = imap.uid_search("ALL").await?;
            ensure!(
                left.is_empty(),
                "{} message(s) are still in {from}; run again",
                left.len()
            );
            imap.select("INBOX").await?;
            imap.delete(from).await?;
        }
        Kind::References => {}
    }
    let (name, f, t) = (account.name.clone(), from.to_owned(), to.to_owned());
    let renamed_boxes = matches!(kind, Kind::Rename | Kind::CaseRename | Kind::CaseResume);
    db.write(move |c| rewrite(c, &name, &f, &t, renamed_boxes))
        .await?;
    report.push_str("\n  done");
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_every_reference_and_only_that_folder() {
        let mut c = Connection::open_in_memory().unwrap();
        db::migrate(&mut c).unwrap();
        c.execute_batch(
            "INSERT INTO accounts(name,preset) VALUES ('a','icloud'),('b','icloud');
             INSERT INTO mailboxes(id,account,name,imap_name,role) VALUES
               (1,'a','Personal','Personal','filed'),(2,'a','Personal/Old','Personal/Old','filed'),(3,'a','Personalia','Personalia','filed'),
               (4,'b','[Gmail]/All Mail','[Gmail]/All Mail','allmail'),(5,'a','Archive','Archive','filed'),(6,'a','Misc','Misc','misc');
             INSERT INTO messages(id,account,mailbox_id,uidvalidity,uid,digest,location,folder,labels,first_seen) VALUES
               (1,'a',1,1,1,'x','Personal','Personal','[]',1),(2,'a',2,1,2,'y','Personal/Old','Personal/Old','[]',1),
               (3,'a',3,1,3,'z','Personalia','Personalia','[]',1),(4,'b',4,1,4,'w','Personal|Library',NULL,'[\"Personal\",\"Library\"]',1);
             INSERT INTO rules(position,id,account,action,dest,conditions) VALUES (1,'r','a','file','Personal/Old','[]'),(2,'s','b','file','Personal','[]');
             INSERT INTO decisions(message_id,account,ts,stage,action,dest,apply_state) VALUES (1,'a',1,'learned','file','Personal','done');
             INSERT INTO reviews VALUES ('a','x','Personal','confirmed',1);
             INSERT INTO suggestions(account,digest,folder,source,created) VALUES ('a','z','Personal','t',1);
             INSERT INTO state VALUES ('folders:a','[\"Personal\",\"Personal/Old\",\"Personalia\"]');
             INSERT INTO route_nodes(account,key,parent,position,description,folder) VALUES ('a','p',NULL,0,'x','Personal/Old');",
        )
        .unwrap();
        rewrite(&mut c, "a", "Personal", "Library/Personal", true).unwrap();
        fn one(c: &Connection, sql: &str) -> String {
            c.query_row(sql, [], |r| r.get(0)).unwrap()
        }
        assert_eq!(
            one(
                &c,
                "SELECT group_concat(folder || '@' || location, ',') FROM (SELECT * FROM messages ORDER BY id)"
            ),
            "Library/Personal@Library/Personal,Library/Personal/Old@Library/Personal/Old,Personalia@Personalia"
        );
        assert_eq!(
            one(
                &c,
                "SELECT group_concat(name, ',') FROM (SELECT name FROM mailboxes ORDER BY id)"
            ),
            "Library/Personal,Library/Personal/Old,Personalia,[Gmail]/All Mail,Archive,Misc"
        );
        assert_eq!(
            one(
                &c,
                "SELECT group_concat(dest, ',') FROM (SELECT dest FROM rules ORDER BY position)"
            ),
            "Library/Personal/Old,Personal"
        );
        assert_eq!(one(&c, "SELECT dest FROM decisions"), "Library/Personal");
        assert_eq!(
            one(&c, "SELECT folder FROM route_nodes"),
            "Library/Personal/Old"
        );
        assert_eq!(one(&c, "SELECT folder FROM reviews"), "Library/Personal");
        assert_eq!(
            one(&c, "SELECT folder FROM suggestions"),
            "Library/Personal"
        );
        assert_eq!(
            one(&c, "SELECT value FROM state WHERE key = 'folders:a'"),
            "[\"Library/Personal\",\"Library/Personal/Old\",\"Personalia\"]"
        );
        // A Gmail merge collapses labels and files the message that two labels left unfiled.
        rewrite(&mut c, "b", "Personal", "Library", false).unwrap();
        assert_eq!(
            one(
                &c,
                "SELECT labels || ' ' || folder || ' ' || location FROM messages WHERE id = 4"
            ),
            "[\"Library\"] Library Library"
        );
        // A merge, or a retry, keeps the old mailbox row for sync to retire.
        rewrite(&mut c, "a", "Archive", "Misc", false).unwrap();
        assert_eq!(
            one(&c, "SELECT name FROM mailboxes WHERE id = 5"),
            "Archive"
        );
    }
}
