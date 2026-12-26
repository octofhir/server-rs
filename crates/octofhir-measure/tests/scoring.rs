//! Exercise the same boundary as the server, using pre-evaluated CQL chunks.

use indexmap::IndexMap;
use octofhir_measure::{Plan, ReportContext, composite};
use serde_json::{Value, json};

fn proportion() -> Value {
    json!({
        "url": "urn:measure:screening",
        "scoring": {"coding": [{"code": "proportion"}]},
        "group": [{
            "population": [
                {"code": {"coding": [{"code": "initial-population"}]}, "criteria": {"expression": "Eligible"}},
                {"code": {"coding": [{"code": "denominator"}]}, "criteria": {"expression": "Eligible"}},
                {"code": {"coding": [{"code": "numerator"}]}, "criteria": {"expression": "Screened"}}
            ],
            "stratifier": [{"criteria": {"expression": "Region"}}]
        }]
    })
}

fn subjects() -> Vec<Vec<IndexMap<String, Value>>> {
    [("east", true), ("west", false)]
        .into_iter()
        .map(|(region, screened)| {
            vec![IndexMap::from([
                ("Eligible".into(), json!(true)),
                ("Screened".into(), json!(screened)),
                ("Region".into(), json!(region)),
            ])]
        })
        .collect()
}

fn context<'a>(
    measure: &'a Value,
    references: &'a [String],
    period: &'a (String, String),
) -> ReportContext<'a> {
    ReportContext {
        measure,
        period,
        references,
        individual: false,
        subject_list: true,
        score_element: "measureScore",
        now: "2025-01-01T00:00:00Z",
        reporter: Some("Organization/1"),
        location: Some("Location/1"),
        subject: Some("Group/1"),
    }
}

#[test]
fn r4_lists_and_strata_preserve_subject_order_across_chunks() {
    let measure = proportion();
    let references = ["Patient/1".to_owned(), "Patient/2".to_owned()];
    let period = ("2024-01-01".to_owned(), "2024-12-31".to_owned());
    let mut source = String::from("library Screening");
    let plan = Plan::parse(&measure).unwrap().prepare(&mut source).unwrap();
    assert_eq!(source, "library Screening");
    let report = plan
        .score(&context(&measure, &references, &period), &subjects())
        .unwrap();
    assert_eq!(report["type"], "subject-list");
    assert_eq!(report["subject"]["reference"], "Group/1");
    assert_eq!(report["reporter"]["reference"], "Organization/1");
    assert!(report.get("location").is_none());
    assert_eq!(report["group"][0]["measureScore"]["value"], 0.5);
    let strata = &report["group"][0]["stratifier"][0]["stratum"];
    assert_eq!(strata[0]["value"]["text"], "east");
    assert_eq!(strata[0]["measureScore"]["value"], 1.0);
    assert_eq!(strata[1]["measureScore"]["value"], 0.0);
    assert_eq!(report["contained"][2]["id"], "group-0-numerator");
    assert_eq!(
        report["contained"][2]["entry"],
        json!([{"item":{"reference":"Patient/1"}}])
    );
}

#[test]
fn r5_composite_uses_the_selected_component_and_quantity_score() {
    let measure = json!({
        "url": "urn:measure:combined",
        "scoring": {"coding": [{"code": "composite"}]},
        "compositeScoring": {"coding": [{"code": "all-or-nothing"}]},
        "relatedArtifact": [{"type": "composed-of", "resource": "urn:measure:screening"}]
    });
    let method = composite::Method::of(&measure).unwrap().unwrap();
    let component = proportion();
    let sources = composite::components(&measure).unwrap();
    assert_eq!(sources[0].canonical, component["url"].as_str().unwrap());
    let plan = sources[0].prepare(&measure, &component).unwrap();
    let references = ["Patient/1".to_owned(), "Patient/2".to_owned()];
    let period = ("2024-01-01".to_owned(), "2024-12-31".to_owned());
    let mut context = context(&measure, &references, &period);
    context.score_element = "measureScoreQuantity";
    context.subject_list = false;
    let result = composite::evaluate(method, &[plan.classify(&subjects())], &references);
    let report = result.report(&context);
    assert_eq!(report["measure"], measure["url"]);
    assert_eq!(report["type"], "summary");
    assert_eq!(report["location"]["reference"], "Location/1");
    assert_eq!(report["group"][0]["measureScoreQuantity"]["value"], 0.5);
    assert!(report["group"][0].get("measureScore").is_none());
    assert!(report.get("contained").is_none());
}
