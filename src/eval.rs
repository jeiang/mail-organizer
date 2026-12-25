//! Time-ordered folder agreement using current rules and older training examples,
//! and how often the routing tree's stored answers were right.

use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::Connection;

use crate::router;
use crate::rules::{self, MESSAGE_COLUMNS, Message};

#[derive(Debug, Default)]
pub struct Tally {
    pub count: usize,
    pub correct: usize,
}

/// Confidence thresholds shown in the sweep.
pub const SWEEP: [f64; 9] = [0.0, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 0.95];

#[derive(Debug, Default)]
pub struct Report {
    pub total: usize,
    pub unfamiliar: usize,
    pub recurring: usize,
    pub by_stage: BTreeMap<&'static str, Tally>,
    /// Stage, confidence, and whether the folder agreed, for every decided
    /// message whose stage carries a confidence.
    pub confident: Vec<(&'static str, f64, bool)>,
}

pub fn evaluate(c: &Connection, account: &str, limit: usize) -> Result<Report> {
    let rules: Vec<_> = rules::load(c, Some(account))?
        .into_iter()
        .filter(|r| !r.has_age())
        .collect();
    let sql = format!(
        "SELECT {MESSAGE_COLUMNS} FROM main.training_messages m WHERE m.account = ?1 AND m.date_ts > 0 ORDER BY m.date_ts DESC LIMIT ?2"
    );
    let messages: Vec<Message> = c
        .prepare(&sql)?
        .query_map(rusqlite::params![account, limit as i64], Message::from_row)?
        .collect::<rusqlite::Result<_>>()?;
    let mut report = Report {
        total: messages.len(),
        ..Report::default()
    };
    let result = (|| {
        for m in &messages {
            c.execute_batch(&format!(
                "DROP VIEW IF EXISTS temp.training_messages;
                 CREATE TEMP VIEW training_messages AS SELECT * FROM main.training_messages WHERE date_ts < {};",
                m.date_ts
            ))?;
            let d = router::decide(c, m, &rules, crate::db::now(), None)?;
            let correct = d.dest.is_some() && d.dest == m.folder;
            let tally = report.by_stage.entry(d.stage).or_default();
            tally.count += 1;
            if correct {
                tally.correct += 1;
            }
            if let Some(confidence) = d.confidence {
                report.confident.push((d.stage, confidence, correct));
            }
            if d.action == "none" {
                let known: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM training_messages WHERE account = ?1 AND from_addr = ?2)",
                    [&m.account, &m.from_addr], |r| r.get(0),
                )?;
                if known {
                    report.recurring += 1;
                } else {
                    report.unfamiliar += 1;
                }
            }
        }
        Ok(report)
    })();
    c.execute_batch("DROP VIEW IF EXISTS temp.training_messages")?;
    result
}

pub fn print(account: &str, r: &Report) {
    println!(
        "{account}: {} time-ordered examples, current folders/rules are not independently verified labels",
        r.total
    );
    let sorted: usize = r
        .by_stage
        .iter()
        .filter(|(s, _)| **s != "none")
        .map(|(_, t)| t.count)
        .sum();
    let correct: usize = r.by_stage.values().map(|t| t.correct).sum();
    println!(
        "  automatic coverage: {}/{} ({:.1}%), folder disagreements: {}/{}",
        sorted,
        r.total,
        100.0 * sorted as f64 / r.total.max(1) as f64,
        sorted - correct,
        sorted
    );
    println!(
        "  unresolved: {} recurring, {} unfamiliar",
        r.recurring, r.unfamiliar
    );
    println!(
        "  {:<10} {:>6} {:>8} {:>9} {:>7}",
        "stage", "count", "agree", "agreement", "share"
    );
    for (stage, t) in &r.by_stage {
        let agreement = if *stage == "none" || t.count == 0 {
            "-".to_owned()
        } else {
            format!("{:.3}", t.correct as f64 / t.count as f64)
        };
        println!(
            "  {stage:<10} {:>6} {:>8} {agreement:>9} {:>7.3}",
            t.count,
            t.correct,
            t.count as f64 / r.total.max(1) as f64
        );
    }
    let mut stages: BTreeMap<&str, Vec<(f64, bool)>> = BTreeMap::new();
    for (stage, confidence, ok) in &r.confident {
        stages.entry(stage).or_default().push((*confidence, *ok));
    }
    print_sweep(&stages, r.total);
}

/// What each confidence threshold decides, by stage or model, and how much of it agrees.
fn print_sweep(answers: &BTreeMap<&str, Vec<(f64, bool)>>, total: usize) {
    if !answers.is_empty() {
        println!(
            "  {:<10} {:>5} {:>8} {:>6} {:>10} {:>9} {:>9}",
            "stage", "at P", "decided", "agree", "precision", "95% floor", "coverage"
        );
    }
    for (stage, answers) in answers {
        for at in SWEEP {
            let decided = answers.iter().filter(|a| a.0 >= at).count();
            let correct = answers.iter().filter(|a| a.0 >= at && a.1).count();
            if decided == 0 {
                continue;
            }
            println!(
                "  {stage:<10} {at:>5.2} {decided:>8} {correct:>6} {:>10.3} {:>9.3} {:>9.3}",
                correct as f64 / decided as f64,
                at_least(correct, decided),
                decided as f64 / total.max(1) as f64
            );
        }
    }
}

/// The precision that `right` of `n` shows with 95 % confidence (the one-sided
/// Clopper-Pearson bound), so a few lucky answers do not pass for proof.
fn at_least(right: usize, n: usize) -> f64 {
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..40 {
        let p: f64 = (low + high) / 2.0;
        // The chance of fewer than `right` at precision p, summed from the logs of its terms.
        let mut term = n as f64 * (1.0 - p).ln();
        let mut fewer = 0.0;
        for i in 0..right {
            fewer += term.exp();
            term += ((n - i) as f64 / (i + 1) as f64 * p / (1.0 - p)).ln();
        }
        if 1.0 - fewer > 0.05 {
            high = p;
        } else {
            low = p;
        }
    }
    low
}

/// The confidence of each model's last answer about new mail, and whether it
/// named the right folder. Counted where that is known: mail you placed or
/// confirmed, and answers you marked wrong.
pub fn verdicts(c: &Connection, account: &str) -> Result<BTreeMap<String, Vec<(f64, bool)>>> {
    let mut stmt = c.prepare(
        "WITH answers AS (
             SELECT v.model, COALESCE(v.confidence, 0) AS confidence, v.folder AS pick, f.folder AS actual,
             (SELECT r.verdict FROM reviews r WHERE r.account = f.account AND r.digest = f.digest AND r.folder = f.folder) AS review,
             (SELECT d.stage FROM decisions d JOIN messages s ON s.id = d.message_id
                 WHERE s.account = f.account AND s.digest = f.digest AND d.dest = f.folder AND d.action = 'file'
                 AND d.apply_state IN ('done', 'imported') ORDER BY d.id DESC LIMIT 1) AS stage
             FROM ai_verdicts v JOIN messages m ON m.id = v.message_id
             JOIN filed_messages f ON f.id = (SELECT MAX(copy.id) FROM filed_messages copy
                 WHERE copy.account = m.account AND copy.digest = m.digest)
             WHERE m.account = ?1 AND v.folder IS NOT NULL AND v.id = (SELECT MAX(x.id) FROM ai_verdicts x
                 WHERE x.message_id = v.message_id AND x.model = v.model AND x.recheck = 0)
         )
         SELECT model, confidence, pick = actual AND review IS NOT 'rejected' FROM answers
         WHERE CASE WHEN review = 'rejected' THEN pick = actual
             ELSE review = 'confirmed' OR stage IS NULL OR stage IN ('manual', 'refile') END",
    )?;
    let mut out: BTreeMap<String, Vec<(f64, bool)>> = BTreeMap::new();
    let mut rows = stmt.query([account])?;
    while let Some(r) = rows.next()? {
        out.entry(r.get(0)?)
            .or_default()
            .push((r.get(1)?, r.get(2)?));
    }
    Ok(out)
}

pub fn print_verdicts(account: &str, models: &BTreeMap<String, Vec<(f64, bool)>>) {
    if models.is_empty() {
        println!("{account}: no stored answers about mail you have placed since");
    }
    for (model, answers) in models {
        println!(
            "{account}, {model}: {} stored answers about new mail whose right folder is known",
            answers.len()
        );
        print_sweep(
            &BTreeMap::from([(model.as_str(), answers.clone())]),
            answers.len(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluation_uses_only_older_deduplicated_examples() {
        let mut c = Connection::open_in_memory().unwrap();
        crate::db::migrate(&mut c).unwrap();
        c.execute_batch("INSERT INTO accounts(name,preset) VALUES ('test','icloud');
            INSERT INTO mailboxes(id,account,name,imap_name,role) VALUES (1,'test','News','News','filed');").unwrap();
        for id in 1..=5 {
            c.execute("INSERT INTO messages(id,account,mailbox_id,uidvalidity,uid,digest,from_addr,folder,date_ts,first_seen)
                VALUES (?1,'test',1,1,?1,?2,'news@example.com','News',?1,1)",
                rusqlite::params![id, format!("message-{id}")]).unwrap();
        }
        c.execute_batch("INSERT INTO messages(id,account,mailbox_id,uidvalidity,uid,digest,from_addr,folder,date_ts,first_seen)
            VALUES (6,'test',1,1,6,'message-1','news@example.com','News',1,1);").unwrap();
        let report = evaluate(&c, "test", 5).unwrap();
        assert_eq!(report.by_stage["none"].count, 3);
        assert_eq!(report.by_stage["learned"].correct, 2);
        assert!(
            report
                .confident
                .iter()
                .any(|(stage, ..)| *stage == "learned")
        );
        let count: i64 = c
            .query_row("SELECT COUNT(*) FROM training_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 5);
    }
}
