//! The routing tree of each account: a question at every branch, a description
//! on every node, and a folder at every leaf. Stored in `route_nodes`; edited
//! on the web page or exchanged as JSON.

use std::collections::HashSet;

use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::rules;

pub const ROOT: &str = "(root)";
pub const FLAT_QUESTION: &str = "Choose the folder this email belongs in.";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    #[serde(default)]
    pub key: String,
    /// When mail belongs under this node; shown to the model as the choice.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub when: String,
    /// Asked to choose among the children.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Node>,
}

impl Node {
    pub fn leaves(&self) -> Vec<&Node> {
        if self.children.is_empty() {
            return vec![self];
        }
        self.children.iter().flat_map(Node::leaves).collect()
    }
}

/// The account's tree, or None when it has none.
pub fn load(c: &Connection, account: &str) -> Result<Option<Node>> {
    // (parent, node without children), in stored order.
    let rows: Vec<(Option<String>, Node)> = c
        .prepare(
            "SELECT parent, key, question, description, folder FROM route_nodes \
             WHERE account = ?1 ORDER BY position",
        )?
        .query_map([account], |r| {
            Ok((
                r.get(0)?,
                Node {
                    key: r.get(1)?,
                    question: r.get(2)?,
                    when: r.get(3)?,
                    folder: r.get(4)?,
                    children: Vec::new(),
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    fn build(node: &Node, rows: &[(Option<String>, Node)]) -> Node {
        let mut out = node.clone();
        out.children = rows
            .iter()
            .filter(|(parent, _)| parent.as_deref() == Some(node.key.as_str()))
            .map(|(_, child)| build(child, rows))
            .collect();
        out
    }
    Ok(rows
        .iter()
        .find(|(_, n)| n.key == ROOT)
        .map(|(_, root)| build(root, &rows)))
}

/// A tree from JSON: a node with `question` and `children`, or a flat map of
/// folder → description, which becomes one question over all of them.
pub fn from_json(v: &Value) -> Result<Node> {
    let mut root: Node = if v.get("children").is_some() {
        serde_json::from_value(v.clone())?
    } else {
        let map = v
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("expected a tree or a map of folder descriptions"))?;
        Node {
            key: ROOT.into(),
            when: String::new(),
            question: FLAT_QUESTION.into(),
            folder: None,
            children: map
                .iter()
                .map(|(folder, when)| {
                    Ok(Node {
                        key: folder.clone(),
                        when: when
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("{folder}: description must be text"))?
                            .to_owned(),
                        question: String::new(),
                        folder: Some(folder.clone()),
                        children: Vec::new(),
                    })
                })
                .collect::<Result<_>>()?,
        }
    };
    root.key = ROOT.into();
    Ok(root)
}

/// Checks shape, keys and that every leaf files into an existing folder.
pub fn validate(c: &Connection, account: &str, root: &Node) -> Result<()> {
    let folders = rules::destinations(c, account)?;
    let mut keys = HashSet::new();
    fn walk(node: &Node, root: bool, folders: &[String], keys: &mut HashSet<String>) -> Result<()> {
        if !root {
            ensure!(
                !node.key.trim().is_empty() && node.key != ROOT,
                "every node needs a key"
            );
            ensure!(
                !node.when.trim().is_empty(),
                "{}: needs a description",
                node.key
            );
        }
        ensure!(keys.insert(node.key.clone()), "{}: duplicate key", node.key);
        if node.children.is_empty() {
            ensure!(!root, "the tree needs at least one folder");
            let Some(folder) = &node.folder else {
                bail!("{}: a leaf needs a folder", node.key)
            };
            ensure!(
                folders.contains(folder)
                    && rules::filing_destination(folder)
                    && !folder.eq_ignore_ascii_case("misc"),
                "{}: {folder} is not a folder the sorter can file into",
                node.key
            );
        } else {
            ensure!(
                node.folder.is_none(),
                "{}: a branch cannot have a folder",
                node.key
            );
            ensure!(
                !node.question.trim().is_empty(),
                "{}: a branch needs a question",
                node.key
            );
            for child in &node.children {
                walk(child, false, folders, keys)?;
            }
        }
        Ok(())
    }
    walk(root, true, &folders, &mut keys)
}

/// Replaces the account's tree.
pub fn store(c: &Connection, account: &str, root: &Node) -> Result<()> {
    validate(c, account, root)?;
    c.execute("DELETE FROM route_nodes WHERE account = ?1", [account])?;
    let mut position = 0;
    fn insert(
        c: &Connection,
        account: &str,
        node: &Node,
        parent: Option<&str>,
        position: &mut i64,
    ) -> Result<()> {
        c.execute(
            "INSERT INTO route_nodes (account, key, parent, position, question, description, folder) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![account, node.key, parent, *position, node.question, node.when, node.folder],
        )?;
        *position += 1;
        for child in &node.children {
            insert(c, account, child, Some(&node.key), position)?;
        }
        Ok(())
    }
    insert(c, account, root, None, &mut position)
}

/// Every account's tree, as `{"account": tree}`.
pub fn export(c: &Connection) -> Result<Value> {
    let accounts: Vec<String> = c
        .prepare("SELECT DISTINCT account FROM route_nodes ORDER BY account")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = serde_json::Map::new();
    for a in accounts {
        if let Some(root) = load(c, &a)? {
            out.insert(a, serde_json::to_value(root)?);
        }
    }
    Ok(Value::Object(out))
}

/// Replaces the trees of the accounts named in `{"account": tree}`, all or none.
pub fn import(c: &mut Connection, doc: &Value) -> Result<Vec<(String, usize)>> {
    let map = doc
        .as_object()
        .ok_or_else(|| anyhow::anyhow!(r#"expected {{"account": tree, ...}}"#))?;
    let tx = c.transaction()?;
    let mut out = Vec::new();
    for (account, tree) in map {
        let root = from_json(tree).map_err(|e| e.context(account.clone()))?;
        store(&tx, account, &root).map_err(|e| e.context(account.clone()))?;
        out.push((account.clone(), root.leaves().len()));
    }
    tx.commit()?;
    Ok(out)
}

/// Updates one node's texts in place.
pub fn edit(c: &Connection, account: &str, key: &str, question: &str, when: &str) -> Result<()> {
    let mut root =
        load(c, account)?.ok_or_else(|| anyhow::anyhow!("{account} has no routing tree"))?;
    fn find<'a>(n: &'a mut Node, key: &str) -> Option<&'a mut Node> {
        if n.key == key {
            return Some(n);
        }
        n.children.iter_mut().find_map(|c| find(c, key))
    }
    let node = find(&mut root, key).ok_or_else(|| anyhow::anyhow!("no node {key}"))?;
    if !node.children.is_empty() {
        node.question = question.trim().to_owned();
    }
    if key != ROOT {
        node.when = when.trim().to_owned();
    }
    store(c, account, &root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        crate::db::migrate(&mut c).unwrap();
        c.execute_batch(
            "INSERT INTO accounts(name,preset) VALUES ('a','icloud');
             INSERT INTO mailboxes(account,name,imap_name,role) VALUES
               ('a','Bank','Bank','filed'),('a','Bank/Alerts','Bank/Alerts','filed'),('a','News','News','filed'),('a','Misc','Misc','misc');",
        )
        .unwrap();
        c
    }

    #[test]
    fn trees_round_trip_and_reject_unknown_folders() {
        let mut c = db();
        let tree = json!({"question":"Which?","children":[
            {"key":"Money","when":"Banking","question":"Alert or not?","children":[
                {"key":"Bank/Alerts","when":"Alerts","folder":"Bank/Alerts"},{"key":"Bank","when":"Other bank mail","folder":"Bank"}]},
            {"key":"News","when":"News","folder":"News"}]});
        assert_eq!(
            import(&mut c, &json!({"a": tree})).unwrap(),
            vec![("a".into(), 3)]
        );
        let exported = export(&c).unwrap();
        assert_eq!(
            from_json(&exported["a"]).unwrap(),
            load(&c, "a").unwrap().unwrap()
        );
        edit(&c, "a", "Money", "Is it an alert?", "Banking mail").unwrap();
        assert_eq!(
            load(&c, "a").unwrap().unwrap().children[0].question,
            "Is it an alert?"
        );
        // A flat map becomes one question.
        import(&mut c, &json!({"a": {"News": "News", "Bank": "Bank"}})).unwrap();
        assert_eq!(load(&c, "a").unwrap().unwrap().leaves().len(), 2);
        // Nothing changes when any account is invalid.
        for bad in [
            json!({"Nowhere": "x"}),
            json!({"Misc": "x"}),
            json!({"News": ""}),
            json!({"question":"q","children":[{"key":"b","when":"w","children":[{"key":"News","when":"w","folder":"News"}]}]}),
        ] {
            assert!(import(&mut c, &json!({"a": bad})).is_err());
        }
        assert_eq!(load(&c, "a").unwrap().unwrap().leaves().len(), 2);
    }
}
