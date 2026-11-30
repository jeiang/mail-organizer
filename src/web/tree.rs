//! Editing the routing tree: the question at each branch and the description
//! of each node, plus JSON import and export.

use super::*;
use crate::routes::{self, Node, ROOT};
use axum::Form;
use axum::response::Redirect;
use sha2::Digest;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/tree", get(page))
        .route("/tree/node", axum::routing::post(save_node))
        .route("/tree/import", axum::routing::post(import))
        .route("/tree/export.json", get(export))
}

#[derive(Deserialize, Default)]
struct TreeQuery {
    account: Option<String>,
}

fn anchor(key: &str) -> String {
    format!("n{}", &hex::encode(sha2::Sha256::digest(key))[..10])
}

fn node_html(csrf: &str, account: &str, n: &Node, depth: usize) -> Markup {
    let id = anchor(&n.key);
    html! {
        li id=(id) {
            details open[depth == 0] {
                summary {
                    strong { @if n.key == ROOT { "Start" } @else { (n.key) } }
                    @if let Some(f) = &n.folder { " → " code { (f) } }
                }
                form method="post" action="/tree/node" {
                    input type="hidden" name="csrf" value=(csrf);
                    input type="hidden" name="account" value=(account);
                    input type="hidden" name="key" value=(n.key);
                    @if !n.children.is_empty() {
                        label for={(id) "-q"} { "Question that chooses among its branches" }
                        textarea id={(id) "-q"} name="question" rows="2" required { (n.question) }
                    }
                    @if n.key != ROOT {
                        label for={(id) "-w"} { "When mail belongs here" }
                        textarea id={(id) "-w"} name="when" rows="3" required { (n.when) }
                    }
                    button type="submit" { "Save" }
                }
                @if !n.children.is_empty() {
                    ul { @for c in &n.children { (node_html(csrf, account, c, depth + 1)) } }
                }
            }
        }
    }
}

async fn page(State(app): State<App>, Query(q): Query<TreeQuery>) -> Page {
    let accounts: Vec<String> = app.accounts.iter().map(|a| a.name.clone()).collect();
    let account = q
        .account
        .filter(|a| accounts.contains(a))
        .or_else(|| accounts.first().cloned())
        .unwrap_or_default();
    let tree = app
        .db
        .read({
            let account = account.clone();
            move |c| routes::load(c, &account)
        })
        .await?;
    let body = html! {
        p { "Mail that no rule or learned pattern places is routed down this tree: the model answers each branch's question by choosing among the descriptions below it, and the folder at the end is its choice. Editing a text asks again about mail still in the Inbox." }
        form method="get" action="/tree" {
            label for="account" { "Account" }
            select id="account" name="account" {
                @for a in &accounts { option value=(a) selected[*a == account] { (a) } }
            }
            button type="submit" { "Show" }
        }
        @match &tree {
            Some(root) => { ul { (node_html(&app.csrf, &account, root, 0)) } }
            None => { p { "This account has no routing tree yet; import one below." } }
        }
        h2 { "Import or export" }
        p { a href="/tree/export.json" download="routing-trees.json" { "Download every tree as JSON" } }
        form method="post" action="/tree/import" {
            input type="hidden" name="csrf" value=(app.csrf.as_ref());
            label for="json" { "Trees to import, as {\"account\": tree}. A tree is a node with question and children, or a map of folder to description. Accounts in the file are replaced; others are kept." }
            textarea id="json" name="json" rows="8" required {}
            button type="submit" { "Import" }
        }
    };
    layout(&app.db, "Routing tree", body).await
}

async fn save_node(State(app): State<App>, Form(form): Form<BTreeMap<String, String>>) -> Response {
    let get = |k: &str| form.get(k).cloned().unwrap_or_default();
    if !valid_csrf(&app, &get("csrf")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (account, key) = (get("account"), get("key"));
    let result = async {
        anyhow::ensure!(
            app.accounts.iter().any(|a| a.name == account),
            "Unknown account."
        );
        let _mutation = app.db.mutations.write().await;
        let (account, key, question, when) =
            (account.clone(), key.clone(), get("question"), get("when"));
        app.db
            .write(move |c| routes::edit(c, &account, &key, &question, &when))
            .await
    }
    .await;
    match result {
        Ok(()) => Redirect::to(&format!(
            "/tree?account={}#{}",
            encode(&account),
            anchor(&key)
        ))
        .into_response(),
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Nothing was changed: {e:#}"),
        )
            .into_response(),
    }
}

async fn import(State(app): State<App>, Form(form): Form<BTreeMap<String, String>>) -> Response {
    if !valid_csrf(
        &app,
        form.get("csrf").map(String::as_str).unwrap_or_default(),
    ) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let result = async {
        let doc: Value =
            serde_json::from_str(form.get("json").map(String::as_str).unwrap_or_default())?;
        let known: Vec<String> = app.accounts.iter().map(|a| a.name.clone()).collect();
        if let Some(map) = doc.as_object() {
            for a in map.keys() {
                anyhow::ensure!(known.contains(a), "Unknown account {a}.");
            }
        }
        let _mutation = app.db.mutations.write().await;
        app.db.write(move |c| routes::import(c, &doc)).await
    }
    .await;
    match result {
        Ok(_) => Redirect::to("/tree").into_response(),
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Nothing was changed: {e:#}"),
        )
            .into_response(),
    }
}

async fn export(State(app): State<App>) -> Result<axum::Json<Value>, Failure> {
    Ok(axum::Json(app.db.read(routes::export).await?))
}
