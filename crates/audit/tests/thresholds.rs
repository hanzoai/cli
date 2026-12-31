//! A synthetic spec, checked against values derived by hand.

use audit::thresholds::{evaluate, Spec};

fn spec(json: &str) -> Result<audit::thresholds::Results, String> {
    evaluate(&serde_json::from_str::<Spec>(json).map_err(|e| e.to_string())?)
}

#[test]
fn gates_of_every_kind() {
    let r = spec(
        r#"{
        "good":[0.9], "mediocre":[0.5], "rho":[0.2],
        "gates":[
          {"name":"three","n":3,"k":3},
          {"name":"split","parts":[{"n":2,"min":1},{"n":2}],"k":3},
          {"name":"clean","n":10,"k":10,"defect":true},
          {"name":"versus","metrics":[{"name":"m","n":1}],"composite":"strict"},
          {"name":"both","all":["three","clean"]}
        ],
        "points":[{"p":0.9,"defect":0.01}]
    }"#,
    )
    .unwrap();
    assert!((r.gates[0].good[0].pass - 0.729).abs() < 1e-12);
    assert!((r.gates[0].p50.unwrap() - 0.5f64.cbrt()).abs() < 1e-12);
    // Four coin flips, three or more: 5/16, none of which empties the first pair.
    assert!((r.gates[1].mediocre[0].pass - 0.3125).abs() < 1e-12);
    // A candidate right where the control is wrong: p(1-p).
    assert!((r.gates[3].good[0].pass - 0.09).abs() < 1e-12);
    assert!(r.gates[3].p50.is_none());
    assert!(
        r.gates[2].p50.is_none(),
        "a defect gate does not move with accuracy"
    );
    assert!((r.gates[3].saturated[0].chance - 0.9).abs() < 1e-12);
    let both = &r.points[0];
    let clean = 0.99f64.powi(10);
    assert!((both.pass - 0.729 * clean).abs() < 1e-12);
    assert!((both.parts.iter().map(|p| p.share).sum::<f64>() - 1.0).abs() < 1e-9);
}

#[test]
fn rejects_what_it_cannot_mean() {
    for bad in [
        r#"{"gates":[{"name":"a","n":3,"k":4}]}"#,
        r#"{"gates":[{"name":"a","n":3}]}"#,
        r#"{"gates":[{"name":"a","all":["b"]}]}"#,
        r#"{"gates":[{"name":"a","n":3,"k":1},{"name":"a","n":3,"k":1}]}"#,
        r#"{"gates":[{"name":"a","n":3,"k":1,"typo":1}]}"#,
        r#"{"good":[1.5]}"#,
        r#"{"paired":[{"name":"x","n":10,"discordance":0.1,"delta":0.2}]}"#,
        r#"{"samples":[{"p1":0.8,"p0":0.9}]}"#,
    ] {
        assert!(spec(bad).is_err(), "{bad}");
    }
}
