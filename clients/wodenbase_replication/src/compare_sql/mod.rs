use super::*;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
mod input;
mod online;
mod options;
mod policy;
mod runner;
mod session;
mod stats;
#[cfg(windows)]
mod windows;
use session::Watch;
fn seeded(seed: u64, b: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(&seed.to_le_bytes());
    h.update(b);
    *h.finalize().as_bytes()
}
use input::{Inventory, Sample};
pub use options::*;
use std::io::{self, Write};

fn publish(path: &Path, contents: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(windows)]
    windows::restrict(temp.path())?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(())
}

fn export(path: &Path, samples: &[Sample]) -> Result<()> {
    let mut sql = String::new();
    for s in samples {
        sql.push_str(&s.sql);
        sql.push_str("\n;\n");
    }
    let mut index = 0;
    policy::split(&sql, |_, s| {
        if !s.trim().is_empty() {
            ensure!(
                samples.get(index).is_some_and(|q| q.sql == s.trim()),
                "export validation failed"
            );
            index += 1;
        }
        Ok(())
    })?;
    ensure!(index == samples.len(), "export count mismatch");
    publish(path, sql.as_bytes())?;
    eprintln!("compare-sql: sensitive SQL export published");
    Ok(())
}

fn ratio(n: u128, d: u128) -> Option<f64> {
    (d > 0).then(|| n as f64 / d as f64)
}
fn summary(
    task: &Task,
    inv: &Inventory,
    samples: &[Sample],
    reports: &mut [Value],
    complete: bool,
) -> (Value, u8) {
    let mut counts = BTreeMap::new();
    let (mut weight, mut cost, mut selected) = (0, 0, 0);
    let (mut slower, mut saved) = (0f64, 0f64);
    let (mut comparable, mut definite, mut issues, mut regressions) = (0, 0, 0, 0);
    let mut difference = false;
    for (s, r) in samples.iter().zip(reports.iter_mut()) {
        selected += s.count as u128;
        let v = r["verdict"].as_str().unwrap_or("not_run").to_owned();
        *counts.entry(v.clone()).or_insert(0usize) += 1;
        if v == "preview" || r["paired_ratio"].is_number() {
            weight += s.count as u128;
            cost += s.total_ps.unwrap_or(0);
            if let Some(delta) = r["paired_delta_ms"].as_f64() {
                comparable += 1;
                let impact = delta * s.count as f64;
                r["impact_ms"] = json!(impact);
                slower += impact.max(0.0);
                saved += (-impact).max(0.0);
            }
        }
        if matches!(
            v.as_str(),
            "regression" | "improvement" | "within_threshold"
        ) {
            definite += 1
        } else if task.args.execute {
            issues += 1
        }
        if v == "regression" {
            regressions += 1
        }
        difference |= matches!(
            v.as_str(),
            "metadata_mismatch" | "result_mismatch" | "regression"
        ) || (r["errors"].is_object()
            && r["errors"]["source"] != r["errors"]["target"]);
    }
    let coverage = complete.then(|| ratio(weight, inv.observed)).flatten();
    let low = coverage.is_some_and(|v| v < task.limits.min_coverage);
    let code =
        if !complete || samples.is_empty() || (task.args.execute && definite == 0 && !difference) {
            1
        } else if low || issues > 0 || regressions > 0 {
            2
        } else {
            0
        };
    let ranking = |key: &str| {
        let mut ranked: Vec<_> = reports
            .iter()
            .filter(|r| r["verdict"] == "regression")
            .collect();
        ranked.sort_by(|a, b| {
            b[key]
                .as_f64()
                .unwrap()
                .total_cmp(&a[key].as_f64().unwrap())
        });
        ranked
            .into_iter()
            .map(|r| r["id"].clone())
            .collect::<Vec<_>>()
    };
    let impact = ranking("impact_ms");
    for id in impact.iter().take(10) {
        if let Some(r) = reports.iter().find(|r| r["id"] == *id) {
            eprintln!(
                "compare-sql: regression {id}, target/source {:.3}, delta {:+.3} ms",
                r["paired_ratio"].as_f64().unwrap(),
                r["paired_delta_ms"].as_f64().unwrap()
            )
        }
    }
    let mut reasons = vec![];
    if !complete {
        reasons.push("incomplete")
    }
    if samples.is_empty() {
        reasons.push("no_samples")
    }
    if low {
        reasons.push("low_coverage")
    }
    if regressions > 0 {
        reasons.push("regression")
    }
    if issues > 0 {
        reasons.push("inconclusive_or_mismatch")
    }
    (
        json!({"selected":samples.len(),"selected_count":selected,"comparable":comparable,"regressions":regressions,"verdicts":counts,
        "executed":reports.iter().filter(|r|r["validate_before"].is_object() || r["phase"].is_string()).count(),
        "coverage":coverage,"coverage_basis":if task.digest(){"template_proxy"}else if task.source==Source::File{"file_occurrence"}else{"observed_count"},
        "eligible_coverage":complete.then(||ratio(weight,inv.eligible)),
        "historical_time_coverage":complete.then(||inv.historical_ps.and_then(|d|ratio(cost,d))),
        "extra_ms":slower,"saved_ms":saved,"net_ms":slower-saved,
        "regression_ranking":{"impact":impact,"ratio":ranking("paired_ratio"),"delta":ranking("paired_delta_ms")},"reasons":reasons}),
        code,
    )
}

pub fn run(task: Task) -> Result<u8> {
    let watch = Watch::new(&task.limits)?;
    let start = Utc::now();
    let mut inventory = Inventory::default();
    let mut environment = json!({});
    let mut samples = vec![];
    let mut reports = Vec::new();
    let result = (|| -> Result<()> {
        samples = input::collect(&task, &mut inventory, &watch)?;
        for s in &samples {
            reports.push(json!({"id":s.id,"location":s.location,"observed_count":s.count,"historical_ps":s.total_ps,
                "template_observed_count":s.group_count,"template_historical_ps":s.group_ps,"observed_variants":s.variants,
                "selection":s.reason,"ordered":s.info.ordered,"table_count":s.info.tables.len(),
                "verdict":if task.args.execute{"not_run"}else{"preview"}}));
        }
        watch.check()?;
        if !samples.is_empty() {
            if task.args.execute {
                runner::execute(&task, &samples, &watch, &mut reports, &mut environment)?
            }
            if let Some(path) = &task.args.export_sql {
                export(path, &samples)?
            }
        }
        watch.check()
    })();
    let complete = result.is_ok();
    let (summary, code) = summary(&task, &inventory, &samples, &mut reports, complete);
    let message = result.err().map(|e| format!("{e:#}"));
    if let Some(e) = &message {
        eprintln!("compare-sql: {e}")
    }
    eprintln!(
        "compare-sql: selected {}, comparable {}, skipped {:?}, reasons {}",
        samples.len(),
        summary["comparable"],
        inventory.skipped,
        summary["reasons"]
    );
    let report = json!({"kind":"wodenbase_replication.compare_sql","version":1,"mode":if task.args.execute{"execute"}else{"preview"},
        "origin":{"type":task.source,"pfs_mode":(task.source==Source::Pfs).then(||task.args.pfs_mode.unwrap_or_default()),
        "since":task.args.since,"until":task.args.until,"min_ms":task.args.min_ms},
        "config":task.limits,"started":start,"finished":Utc::now(),"complete":complete,"error":message,"cancellation":watch.kill_status(),
        "collection":inventory,"environment":environment,"summary":summary,"samples":reports,"exit_code":code});
    let mut contents = serde_json::to_vec(&report)?;
    contents.push(b'\n');
    ensure!(contents.len() <= 32 * 1024 * 1024, "report exceeds 32 MiB");
    if let Some(path) = &task.output {
        publish(path, &contents)?
    } else {
        io::stdout().lock().write_all(&contents)?
    }
    Ok(code)
}

#[cfg(test)]
mod tests;
