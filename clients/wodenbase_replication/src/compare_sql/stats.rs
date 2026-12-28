use super::*;
use runner::Pair;

fn median(mut x: Vec<f64>) -> f64 {
    x.sort_unstable_by(f64::total_cmp);
    let mid = x.len() / 2;
    (x[(x.len() - 1) / 2] + x[mid]) / 2.0
}
fn describe(pairs: &[Pair], side: usize) -> Value {
    let mut t: Vec<_> = pairs
        .iter()
        .map(|p| p.times[side].ns as f64 / 1e6)
        .collect();
    t.sort_unstable_by(f64::total_cmp);
    let n = t.len();
    let first: Vec<_> = pairs
        .iter()
        .filter_map(|p| p.times[side].first_ns.map(|v| v as f64 / 1e6))
        .collect();
    let q = |p: usize| t[(n * p).div_ceil(100) - 1];
    json!({"n":n,"min_ms":t[0],"max_ms":t[n-1],"mean_ms":t.iter().sum::<f64>()/n as f64,
        "p50_ms":median(t.clone()),"p95_ms":(n>=20).then(||q(95)),"p99_ms":(n>=100).then(||q(99)),
        "first_row_p50_ms":(!first.is_empty()).then(||median(first)),
        "rows":pairs[0].times[side].rows,"bytes":pairs[0].times[side].bytes})
}

pub fn analyze(pairs: &[Pair], limits: &Limits) -> Value {
    if pairs.is_empty() || pairs.iter().any(|p| p.times.iter().any(|t| t.ns == 0)) {
        return json!({"verdict":"below_resolution"});
    }
    let ratios = pairs
        .iter()
        .map(|p| p.times[1].ns as f64 / p.times[0].ns as f64)
        .collect();
    let delta = |p: &Pair| (p.times[1].ns as f64 - p.times[0].ns as f64) / 1e6;
    let diffs: Vec<_> = pairs.iter().map(delta).collect();
    let n = diffs.len();
    let d = median(diffs.clone());
    let r = median(ratios);
    let mad = median(diffs.iter().map(|v| (v - d).abs()).collect());
    let order = |first| {
        let v: Vec<_> = pairs
            .iter()
            .filter(|p| p.source_first == first)
            .map(delta)
            .collect();
        (!v.is_empty()).then(|| median(v))
    };
    let (ab, ba) = (order(true), order(false));
    let slower = diffs.iter().filter(|v| **v > 0.0).count();
    let faster = diffs.iter().filter(|v| **v < 0.0).count();
    let verdict = if n < 20 {
        "insufficient_samples"
    } else if r >= limits.regression_ratio && d >= limits.regression_ms {
        if slower * 5 >= 4 * n && ab.is_some_and(|x| x > 0.0) && ba.is_some_and(|x| x > 0.0) {
            "regression"
        } else {
            "uncertain"
        }
    } else if r <= 1.0 / limits.regression_ratio && d <= -limits.regression_ms {
        if faster * 5 >= 4 * n && ab.is_some_and(|x| x < 0.0) && ba.is_some_and(|x| x < 0.0) {
            "improvement"
        } else {
            "uncertain"
        }
    } else {
        "within_threshold"
    };
    json!({"verdict":verdict,"source":describe(pairs,0),"target":describe(pairs,1),"paired_ratio":r,
        "paired_delta_ms":d,"mad_ms":mad,"source_first_delta_ms":ab,"target_first_delta_ms":ba,
        "slower_pairs":slower,"faster_pairs":faster})
}

#[test]
fn golden() {
    let l = Task::new(
        "db".into(),
        Args {
            from: Some(Source::Pfs),
            ..Default::default()
        },
        Tuning::default(),
        None,
    )
    .unwrap()
    .limits;
    let run = |pairs: &[(u64, u64)], n| {
        analyze(
            &(0..n)
                .map(|i| {
                    let (s, t) = pairs[i % pairs.len()];
                    Pair {
                        source_first: i % 2 == 0,
                        times: [s, t].map(|x| runner::Timing::sample(x * 100_000)),
                    }
                })
                .collect::<Vec<_>>(),
            &l,
        )
    };
    for (s, t, v) in [
        (50, 60, "regression"),
        (1, 4, "within_threshold"),
        (120, 80, "improvement"),
        (0, 1, "below_resolution"),
    ] {
        assert_eq!(run(&[(s, t)], 20)["verdict"], v);
    }
    assert_eq!(run(&[(10, 10)], 19)["verdict"], "insufficient_samples");
    assert_eq!(run(&[(80, 160), (80, 80)], 20)["verdict"], "uncertain");
    let a = run(&[(10, 20), (100, 100), (1000, 1200)], 24);
    assert_eq!(a["paired_ratio"], 1.2);
    assert_eq!(a["paired_delta_ms"], 1.0);
    assert_eq!(a["verdict"], "uncertain");
    let seq = (1..=100).map(|n| (10, 10 * n)).collect::<Vec<_>>();
    let a = run(&seq, 20);
    assert_eq!(a["target"]["p50_ms"], 10.5);
    assert_eq!(a["target"]["p95_ms"], 19.0);
    assert!(a["target"]["p99_ms"].is_null());
    assert_eq!(run(&seq, 100)["target"]["p99_ms"], 99.0);
}
