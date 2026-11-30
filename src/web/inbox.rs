//! Inbox triage: why each message is still in the Inbox, and moving it.

use super::*;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/move/{id}", post(move_message))
        .route("/retry/{id}", post(retry))
}

pub(super) struct Message {
    id: String,
    account: String,
    date: String,
    from: String,
    subject: String,
    seen: bool,
    flagged: bool,
    decision: String,
    stage: String,
    apply_state: String,
    apply_error: String,
    detail: Value,
    trace_id: String,
}

pub(super) fn load(c: &Connection) -> anyhow::Result<Vec<Message>> {
    Ok(rows(
        c,
        "SELECT m.id, m.account, m.date_ts, m.from_addr, m.subject, m.seen, m.flagged, d.id, d.stage, \
         d.apply_state, d.apply_error, d.detail, d.trace_id \
         FROM messages m LEFT JOIN decisions d ON d.id = (SELECT MAX(id) FROM decisions WHERE message_id = m.id) \
         WHERE m.gone_at IS NULL AND m.in_inbox = 1 AND m.sent = 0 ORDER BY m.first_seen, m.id",
        &[],
    )?
    .into_iter()
    .map(|mut r| {
        let mut take = |i: usize| std::mem::take(&mut r[i]);
        Message {
            id: take(0),
            account: take(1),
            date: take(2),
            from: take(3),
            subject: take(4),
            seen: take(5) == "1",
            flagged: take(6) == "1",
            decision: take(7),
            stage: take(8),
            apply_state: take(9),
            apply_error: take(10),
            detail: serde_json::from_str(&take(11)).unwrap_or_default(),
            trace_id: take(12),
        }
    })
    .collect())
}

fn why(m: &Message) -> String {
    if m.flagged {
        "Flagged, so it stays.".into()
    } else if !m.seen {
        "Unread; it waits until you read it.".into()
    } else if m.apply_state == "pending" {
        "Queued to move.".into()
    } else if m.apply_state == "failed" {
        format!("The server refused the move: {}", m.apply_error)
    } else if m.apply_state == "done" || m.apply_state == "imported" {
        "Decided before; not replayed automatically.".into()
    } else if !m.apply_error.is_empty() {
        format!("Held by a safety check: {}", m.apply_error)
    } else if m.stage == "none" {
        m.detail
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("No confident match; reconsidered after each sync.")
            .into()
    } else if m.decision.is_empty() {
        "Not evaluated yet.".into()
    } else {
        "Preview decision; nothing queued.".into()
    }
}

/// The classifier's top folders and their probabilities, best first.
fn candidates(model: &Value) -> String {
    model
        .get("top")
        .and_then(Value::as_array)
        .map(|top| {
            top.iter()
                .filter_map(|entry| {
                    let folder = entry.get(0)?.as_str()?;
                    let p = entry.get(1)?.as_f64()?;
                    Some(format!("{folder} {p:.2}"))
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

pub(super) fn render(app: &App, messages: &[Message]) -> Markup {
    html! {
        section id="inbox" aria-label="Inbox" {
            form class="split" method="post" action="/move" data-js {
                input type="hidden" name="csrf" value=(app.csrf.as_ref());
                div class="list" {
                    @if messages.is_empty() { p class="empty" { "The Inbox is clear." } }
                    @for m in messages { (row(app, m)) }
                }
                div id="pane" class="pane" aria-live="polite" {}
            }
        }
    }
}

fn row(app: &App, m: &Message) -> Markup {
    let ai = m.detail.get("ai");
    let tree_folder = ai.and_then(|a| a.get("folder")).and_then(Value::as_str);
    let suggestion = ai.and_then(|a| a.get("suggestion")).and_then(Value::as_str);
    let movable = !m.flagged && m.apply_state != "pending";
    let why = why(m);
    html! {
        div class="row" data-key=(m.id) data-account=(m.account) {
            span class="mark" aria-hidden="true" { @if m.flagged { "⚑" } @else if !m.seen { "●" } @else if m.apply_state == "failed" { "!" } }
            div class="sum" {
                div class="l1" { strong class="s" { (m.from) } span class="mute small" { (time(&m.date)) } }
                div class="s" { (subject_text(&m.subject)) }
                div class="s mute small" { @if let Some(f) = tree_folder { "→ " (f) " · " } (why) }
            }
            div class="detail" {
                p class="mute" { (m.from) " · " (m.account) " · " (time(&m.date)) }
                h2 { (subject_text(&m.subject)) }
                div class="bar" {
                    @if movable {
                        @if let Some(f) = tree_folder {
                            button type="submit" class="primary" formaction={ "/move/" (m.id) } name="folder" value=(f) data-key="y" { "Move to " (f) " " kbd { "y" } }
                        }
                        @if let Some(s) = suggestion {
                            button type="submit" formaction={ "/move/" (m.id) } name="create" value=(s) data-key="c" { "Create " (s) " and move " kbd { "c" } }
                        }
                        button type="button" data-move=(m.id) data-key="m" { "Move to… " kbd { "m" } }
                    }
                    @if m.apply_state == "failed" {
                        button type="submit" formaction={ "/retry/" (m.decision) } data-key="t" { "Retry " kbd { "t" } }
                    }
                }
                dl {
                    dt { "Why it's here" } dd { (why) }
                    @if let Some(ai) = ai {
                        dt { "Routing tree" }
                        dd {
                            (tree_folder.unwrap_or("no folder fits"))
                            @if let Some(p) = ai.get("confidence").and_then(Value::as_f64) { " (" (format!("{p:.2}")) ")" }
                            @if let Some(reason) = ai.get("reason").and_then(Value::as_str).filter(|r| !r.is_empty()) { " — " (reason) }
                        }
                    }
                    @if let Some(model) = m.detail.get("model") { dt { "Classifier" } dd { (candidates(model)) } }
                    @if !m.stage.is_empty() { dt { "Last decision" } dd { (stage_label(&m.stage)) } }
                    @if !m.trace_id.is_empty() {
                        dt { "Trace" }
                        dd { @if app.trace_url.is_empty() { code { (m.trace_id) } } @else { a href=(app.trace_url.replace("{trace_id}", &m.trace_id)) { code { (m.trace_id) } } } }
                    }
                }
            }
        }
    }
}

/// Files one inbox message where the owner chose: `folder`, or `create`,
/// which makes the folder first.
async fn move_message(
    State(app): State<App>,
    axum::extract::Path(id): axum::extract::Path<i64>,
    axum::Form(form): axum::Form<BTreeMap<String, String>>,
) -> Response {
    let field = |k: &str| form.get(k).map(String::as_str).unwrap_or_default();
    if !valid_csrf(&app, field("csrf")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let create = form.contains_key("create");
    let folder = field(if create { "create" } else { "folder" })
        .trim()
        .to_owned();
    let result = async {
        let account: String = app
            .db
            .read(move |c| {
                Ok(c.query_row(
                    "SELECT account FROM messages WHERE id = ?1 AND in_inbox = 1 AND gone_at IS NULL AND sent = 0",
                    [id],
                    |r| r.get(0),
                )?)
            })
            .await
            .map_err(|_| anyhow::anyhow!("This message is no longer in the inbox."))?;
        let Some(config) = app.accounts.iter().find(|a| a.name == account) else {
            anyhow::bail!("Unknown account.");
        };
        anyhow::ensure!(
            rules::filing_destination(&folder),
            "{folder:?} is not a folder the sorter can file into."
        );
        if create {
            crate::sync::create_folder(config, &folder).await?;
        }
        let _mutation = app.db.mutations.write().await;
        app.db
            .write(move |c| {
                if !create {
                    anyhow::ensure!(
                        rules::destinations(c, &account)?.contains(&folder),
                        "{folder} does not exist in {account}."
                    );
                }
                let m = c.query_row(
                    &format!("SELECT {} FROM messages m WHERE m.id = ?1", rules::MESSAGE_COLUMNS),
                    [id],
                    rules::Message::from_row,
                )?;
                let tx = c.transaction()?;
                tx.execute(
                    "UPDATE decisions SET apply_state = 'skipped', apply_error = 'superseded' \
                     WHERE message_id = ?1 AND apply_state = 'pending'",
                    [id],
                )?;
                let d = crate::router::Decision {
                    stage: crate::apply::MANUAL,
                    action: "file",
                    dest: Some(folder),
                    key: None,
                    confidence: None,
                    detail: serde_json::json!({}),
                };
                crate::router::record(&tx, &m, &d, db::now(), Some("pending"))?;
                tx.commit()?;
                Ok(())
            })
            .await
    }
    .await;
    match result {
        Ok(()) => {
            app.db.refresh.send_replace(());
            done(form.contains_key("js"), "/#inbox")
        }
        Err(e) => refused("Message was not moved", e),
    }
}

async fn retry(
    State(app): State<App>,
    axum::extract::Path(id): axum::extract::Path<i64>,
    axum::Form(form): axum::Form<BTreeMap<String, String>>,
) -> Response {
    if !valid_csrf(
        &app,
        form.get("csrf").map(String::as_str).unwrap_or_default(),
    ) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let _mutation = app.db.mutations.write().await;
    let result = app
        .db
        .write(move |c| {
            c.execute(
                "UPDATE decisions SET apply_state = 'pending', apply_error = NULL WHERE id = ?1 AND apply_state = 'failed' \
                 AND id = (SELECT MAX(d.id) FROM decisions d WHERE d.message_id = decisions.message_id) \
                 AND EXISTS (SELECT 1 FROM messages m WHERE m.id = decisions.message_id AND m.gone_at IS NULL)",
                [id],
            )?;
            Ok(())
        })
        .await;
    match result {
        Ok(()) => {
            app.db.refresh.send_replace(());
            done(form.contains_key("js"), "/#inbox")
        }
        Err(e) => Failure(e).into_response(),
    }
}
