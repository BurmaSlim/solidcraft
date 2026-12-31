use super::*;
use serde_json::json;

/// Units, with the test's own scale to millimetres, radians, grams, mm³ or mm² and kind.
const UNITS: [(&str, f64, char); 14] = [
    ("mm", 1.0, 'L'),
    ("cm", 10.0, 'L'),
    ("m", 1000.0, 'L'),
    ("in", 25.4, 'L'),
    ("deg", std::f64::consts::PI / 180.0, 'A'),
    ("degrees", std::f64::consts::PI / 180.0, 'A'),
    ("rad", 1.0, 'A'),
    ("", 1.0, 'U'),
    ("kg", 1000.0, 'M'),
    ("g", 1.0, 'M'),
    ("mm³", 1.0, 'V'),
    ("cm³", 1000.0, 'V'),
    ("m²", 1e6, 'R'),
    ("cm²", 100.0, 'R'),
];
fn text(base: f64, (unit, scale, _): (&str, f64, char)) -> String {
    if unit.is_empty() { format!("{}", base / scale) } else { format!("{} {unit}", base / scale) }
}

/// #23394, the generated test over the comparison: one quantity written in two units is equal, two quantities 1 % or more apart differ, and a
/// pair of kinds that can't be compared, or text that is not a number, is unknown. The expectation comes from the quantities, not from the
/// code.
#[test]
fn every_pair_of_units_and_values_compares_as_its_numbers_say() {
    let mut cases = 0;
    for a in UNITS {
        for b in UNITS {
            for quantity in [0.0, 5.0, 1234.5, 1e-6, -40.0] {
                let other = quantity * 1.5 + 1.0;
                let comparable = a.2 == b.2;
                // The file's side also goes through the recorder, from a design holding `quantity` in `a`'s unit.
                let mut doc = Document::default();
                doc.add_user_param("p", &text(quantity, a).replace("degrees", "deg"), Some(a.0), None).unwrap(); // No `degrees` in an expression.
                let mut l = DesignLink { path: "part.sc".into(), parameter_expressions: [("p".into(), "p".into())].into(), ..DesignLink::default() };
                l.record_read("d".into(), Some(&doc));
                let kept = l.parameter_source_values.as_ref().and_then(|r| r.get("p")?.as_str()).unwrap_or_default().to_string();
                let unit = kept.split_once(' ').map_or("", |(_, u)| u); // The whole word: `mm²` is not `m²`.
                assert!(compare_value(&kept, &text(quantity, a)) == ValueState::Equal && unit == a.0, "{kept} for {}", text(quantity, a));
                for (in_file, passed, equal) in [(text(quantity, a), text(quantity, b), true), (text(quantity, a), text(other, b), false)] {
                    cases += 1;
                    let (expected, outcome) = match (comparable, equal) {
                        (false, _) => (ValueState::Unknown, Outcome::Unknown),
                        (true, true) => (ValueState::Equal, Outcome::Same),
                        (true, false) => (ValueState::Differs, Outcome::Differs),
                    };
                    assert_eq!(compare_value(&in_file, &passed), expected, "{in_file} / {passed}");
                    l.parameters = [("p".into(), passed.clone())].into();
                    assert_eq!(
                        decide(&l, l.passes_values(), &LinkFacts { file: FileSeen::Current, ..LinkFacts::default() }).outcome,
                        outcome,
                        "{kept} / {passed}"
                    );
                }
                // `1e308 m` and `1e-320 nm` are numbers, but not ones in millimetres.
                for not_a_number in ["five mm", "", "5 furlongs", "NaN mm", "inf", "1e308 m", "1e-320 nm"] {
                    assert_eq!(compare_value(not_a_number, &text(quantity, b)), ValueState::Unknown, "{not_a_number}");
                    assert_eq!(compare_value(&text(quantity, a), not_a_number), ValueState::Unknown, "{not_a_number}");
                }
            }
        }
    }
    assert!(cases > 600, "{cases}");
}

fn link(passed: &[(&str, &str)], recorded: Option<&[(&str, serde_json::Value)]>) -> DesignLink {
    DesignLink {
        path: "part.sc".into(),
        parameter_expressions: passed.iter().map(|(n, _)| (n.to_string(), n.to_string())).collect(),
        parameters: passed.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect(),
        parameter_source_values: recorded.map(|r| r.iter().map(|(n, v)| (n.to_string(), v.clone())).collect()),
        ..DesignLink::default()
    }
}

/// #23394, the generated test over the decision. Two passed values, each equal, different, missing from the record or recorded as something
/// other than text, with and without a record (read from the file's bytes or not), under every set of facts. Each reason the bodies are
/// out of date wins alone over any values; where two hold, the table says which; with none, a known difference shows the mark, then an
/// unknown value. The differences and unknown names are the ones the case was built with.
#[test]
fn every_link_and_set_of_facts_decides_as_the_order_says() {
    let files = [FileSeen::Unchecked, FileSeen::Current, FileSeen::Changed, FileSeen::Missing];
    let passes = [Ok(false), Ok(true), Err("`h` = `lift`: unknown parameter `lift`".to_string())];
    let mut cases = 0;
    for a in 0..4 {
        for b in 0..4 {
            for (with_record, from) in [(true, Some("d")), (true, Some("older")), (true, None), (false, Some("d"))] {
                // 0 equal, 1 differs, 2 missing from the record, 3 not text in the record.
                let entry = |state: usize, name: &'static str| match state {
                    0 => Some((name, json!("5 mm"))),
                    1 => Some((name, json!("7 mm"))),
                    2 => None,
                    _ => Some((name, json!({"text": "five"}))),
                };
                let recorded: Vec<_> = [entry(a, "a"), entry(b, "b")].into_iter().flatten().collect();
                let mut l = link(&[("a", "0.5 cm"), ("b", "5 mm")], with_record.then_some(&recorded[..]));
                (l.parameter_source_sha256, l.file_sha256) = (from.map(Into::into), from.map(|_| "d".into()));
                let known = with_record && from == Some("d");
                let differs: Vec<&str> = [("a", a), ("b", b)].into_iter().filter(|(_, s)| known && *s == 1).map(|(n, _)| n).collect();
                let unknown: Vec<&str> = [("a", a), ("b", b)].into_iter().filter(|(_, s)| !known || *s >= 2).map(|(n, _)| n).collect();
                for file in files {
                    for passes_other in &passes {
                        for new_match in [false, true] {
                            cases += 1;
                            let facts = LinkFacts { file, passes_other_values: passes_other.clone(), new_match };
                            let got = decide(&l, l.passes_values(), &facts);
                            let case = format!("{a} {b} record {with_record} from {from:?} {facts:?}: {got:?}");
                            assert_eq!(got.known, known, "{case}");
                            assert_eq!(got.differs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), differs, "{case}");
                            assert!(got.differs.iter().all(|d| d.in_file == "7 mm" && d.passed == l.parameters[&d.name]), "{case}");
                            assert_eq!(got.unknown, unknown, "{case}");
                            // Each reason alone.
                            let alone = match (file, passes_other, new_match) {
                                (FileSeen::Missing, Ok(false), false) => Some(BodiesReason::FileMissing),
                                (FileSeen::Unchecked, Ok(false), false) => Some(BodiesReason::NotChecked),
                                (FileSeen::Changed, Ok(false), false) => Some(BodiesReason::FileChanged),
                                (FileSeen::Current, Err(why), false) => Some(BodiesReason::Expression(why.clone())),
                                (FileSeen::Current, Ok(true), false) => Some(BodiesReason::OtherValues),
                                (FileSeen::Current, Ok(false), true) => Some(BodiesReason::NewMatch),
                                _ => None,
                            };
                            let collision = match (file, passes_other, new_match) {
                                (FileSeen::Missing, _, _) => Some(BodiesReason::FileMissing),
                                (FileSeen::Unchecked, _, _) => Some(BodiesReason::NotChecked),
                                (FileSeen::Changed, _, _) => Some(BodiesReason::FileChanged),
                                (_, Err(why), true) => Some(BodiesReason::Expression(why.clone())),
                                (_, Ok(true), true) => Some(BodiesReason::OtherValues),
                                _ => None,
                            };
                            let expected = match alone.or(collision) {
                                Some(reason) => Outcome::BodiesOutOfDate(reason),
                                None if !differs.is_empty() => Outcome::Differs,
                                None if !unknown.is_empty() => Outcome::Unknown,
                                None => Outcome::Same,
                            };
                            assert_eq!(got.outcome, expected, "{case}");
                        }
                    }
                }
            }
        }
    }
    assert!(cases > 1500, "{cases}");
    // Not affected: no values passed, a STEP file, no path.
    let passing = link(&[("a", "5 mm")], Some(&[("a", json!("7 mm"))]));
    let imported = DesignLink { importer: Some(crate::LinkImporter::default()), ..passing.clone() };
    let step = DesignLink { step_names: Some("auto".into()), ..passing.clone() };
    for l in [link(&[], Some(&[])), step, imported, DesignLink { path: String::new(), ..passing }] {
        let got = decide(&l, l.passes_values(), &LinkFacts::default());
        assert_eq!((got.outcome, got.differs.len(), got.unknown.len()), (Outcome::NotAffected, 0, 0), "{l:?}");
    }
}

/// #23394: a read records the design's own number values (a text parameter or an unknown unit left out) and their digest.
#[test]
fn a_read_records_the_designs_own_number_values_and_leaves_text_out() {
    let mut doc = Document::default();
    doc.add_user_param("h", "2 * 2.5", Some("mm"), None).unwrap();
    doc.add_user_param("tilt", "30", Some("degrees"), None).unwrap();
    doc.add_user_param("label", "\"Door\"", Some("text"), None).unwrap();
    doc.add_user_param("tiny", "1e-320 mm", Some("km"), None).unwrap();
    doc.add_user_param("count", "3", Some(""), None).unwrap();
    doc.add_user_param("slope", "5", Some("mm"), None).unwrap();
    doc.params.last_mut().unwrap().unit = "grad".into(); // A newer build's unit.
    doc.add_user_param("width", "2 * slope", Some("mm"), None).unwrap();
    doc.add_user_param("load", "2 kg", Some("kg"), None).unwrap();
    let mut link = DesignLink::default();
    link.record_read("digest".into(), Some(&doc));
    let own = [("count", "3"), ("h", "5 mm"), ("load", "2 kg"), ("tilt", "30 degrees")].map(|(n, v)| (n.to_string(), json!(v)));
    let record = |l: &DesignLink| (l.parameter_source_values.clone(), l.parameter_source_sha256.clone(), l.file_sha256.clone());
    assert_eq!(record(&link), (Some(own.into()), Some("digest".into()), Some("digest".into())));
    for (passed, outcome) in [("2000 g", Outcome::Same), ("1.5 kg", Outcome::Differs)] {
        let mut l = DesignLink { path: "part.sc".into(), ..link.clone() };
        (l.parameter_expressions, l.parameters) = ([("load".into(), "load".into())].into(), [("load".into(), passed.into())].into());
        assert_eq!(decide(&l, l.passes_values(), &LinkFacts { file: FileSeen::Current, ..LinkFacts::default() }).outcome, outcome, "{passed}");
    }
    assert_eq!(compare_value("30 degrees", "0.5235987755982988 rad"), ValueState::Equal);
    link.record_read("step".into(), None);
    assert_eq!(record(&link), (None, None, Some("step".into())), "a STEP file records no values");
}
