//! A check's `JUnit` XML report, read into per-test outcomes (R3.22, ADR
//! 0105).
//!
//! The root is `<testsuites>` or `<testsuite>`; every `<testcase>` under it
//! is a test, its id `classname::name`, or `name` when `classname` is
//! absent or empty. A `<failure>` or `<error>` inside a case makes it
//! `fail`, else a `<skipped>` makes it `skip`, else it is `pass`: nextest's
//! `<flakyFailure>` under a passing retry is `pass`, and its
//! `<rerunFailure>` beside a `<failure>` is `fail`. An id reported twice
//! takes the worse state (`fail` over `pass` over `skip`).
//!
//! The report is the tree's code's output, so it is read as hostile (S-340):
//! a `DOCTYPE` refuses it (quick-xml processes no DTD), only XML's five
//! entities and character references decode, and the bounds below hold.

use std::collections::BTreeMap;

use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};
use reef_evidence::TestState;

/// The most tests a report may hold.
pub const MAX_TESTS: usize = 100_000;

/// The longest test id, in bytes.
pub const MAX_TEST_ID_BYTES: usize = 1_024;

/// Each test of a report and its state (never [`TestState::Absent`]), by id.
pub type Outcomes = BTreeMap<String, TestState>;

/// The entities XML defines; any other refuses the report.
const XML_ENTITIES: [&str; 5] = ["lt", "gt", "amp", "apos", "quot"];

/// Each test of a `JUnit` XML report and its state, by id. The message says
/// why a report is refused.
pub fn parse(bytes: &[u8]) -> Result<Outcomes, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| {
        format!(
            "not UTF-8 (byte {} is not part of a UTF-8 character)",
            error.valid_up_to()
        )
    })?;
    let mut reader = quick_xml::Reader::from_str(text);
    let mut report = Report::default();
    loop {
        let at = reader.buffer_position();
        let event = reader
            .read_event()
            .map_err(|error| format!("at byte {}: {error}", reader.error_position()))?;
        match event {
            Event::DocType(_) => return Err(format!("at byte {at}: a DOCTYPE; a report has none")),
            Event::Start(element) => report.open(&element, at)?,
            Event::Empty(element) => {
                report.open(&element, at)?;
                report.close();
            }
            Event::End(_) => report.close(),
            Event::GeneralRef(reference) => {
                if reference.is_char_ref() {
                    reference
                        .resolve_char_ref()
                        .map_err(|error| format!("at byte {at}: {error}"))?;
                } else if !XML_ENTITIES.contains(&&*reference) {
                    return Err(format!(
                        "at byte {at}: the entity &{}; is not one XML defines",
                        &*reference
                    ));
                }
            }
            Event::Eof => break,
            Event::Text(_)
            | Event::CData(_)
            | Event::Comment(_)
            | Event::Decl(_)
            | Event::PI(_) => {}
        }
    }
    if !report.rooted {
        return Err("no <testsuites> or <testsuite> root".into());
    }
    if report.depth > 0 {
        return Err("the report ends inside an element".into());
    }
    Ok(report.outcomes)
}

/// A report as it is read.
#[derive(Default)]
struct Report {
    outcomes: Outcomes,
    /// Elements open, the root's included.
    depth: usize,
    /// Whether the root was seen.
    rooted: bool,
    /// Testcases read.
    cases: usize,
    /// The open testcase: its id, its state so far, and its depth.
    case: Option<(String, TestState, usize)>,
}

impl Report {
    /// An element opens at byte `at`: the root, a testcase, or a mark on the
    /// open testcase.
    fn open(&mut self, element: &BytesStart<'_>, at: u64) -> Result<(), String> {
        // Every attribute is checked, read or not: no repeated one, and no
        // entity beyond XML's five.
        for attribute in element.attributes() {
            attribute
                .map_err(|error| format!("at byte {at}: {error}"))?
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|error| format!("at byte {at}: {error}"))?;
        }
        let name = element.name();
        if self.depth == 0 {
            if self.rooted {
                return Err(format!("at byte {at}: a second root element"));
            }
            if !matches!(name.as_ref(), "testsuites" | "testsuite") {
                return Err(format!(
                    "the root is <{}>, not <testsuites> or <testsuite>",
                    name.as_ref()
                ));
            }
            self.rooted = true;
        }
        self.depth += 1;
        match name.as_ref() {
            "testcase" => {
                if self.case.is_some() {
                    return Err(format!("at byte {at}: a <testcase> inside a <testcase>"));
                }
                self.cases += 1;
                if self.cases > MAX_TESTS {
                    return Err(format!("more than {MAX_TESTS} tests"));
                }
                self.case = Some((case_id(element, at)?, TestState::Pass, self.depth));
            }
            "failure" | "error" => {
                if let Some((_, state, _)) = &mut self.case {
                    *state = TestState::Fail;
                }
            }
            "skipped" => {
                if let Some((_, state, _)) = &mut self.case
                    && *state != TestState::Fail
                {
                    *state = TestState::Skip;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The innermost element closes; a testcase is recorded, the worse
    /// state winning when its id is already there.
    fn close(&mut self) {
        if let Some((_, _, depth)) = &self.case
            && *depth == self.depth
            && let Some((id, state, _)) = self.case.take()
        {
            self.outcomes
                .entry(id)
                .and_modify(|seen| *seen = worse(*seen, state))
                .or_insert(state);
        }
        self.depth = self.depth.saturating_sub(1);
    }
}

/// A testcase's id: `classname::name`, or `name` alone.
fn case_id(element: &BytesStart<'_>, at: u64) -> Result<String, String> {
    let attribute = |key: &str| -> Result<Option<String>, String> {
        let Some(attribute) = element
            .try_get_attribute(key)
            .map_err(|error| format!("at byte {at}: {error}"))?
        else {
            return Ok(None);
        };
        let value = attribute
            .normalized_value(XmlVersion::Implicit1_0)
            .map_err(|error| format!("at byte {at}: the testcase's {key}: {error}"))?;
        Ok(Some(value.into_owned()))
    };
    let name = attribute("name")?
        .filter(|name| !name.is_empty())
        .ok_or_else(|| format!("at byte {at}: a <testcase> with no name"))?;
    let id = match attribute("classname")? {
        Some(class) if !class.is_empty() => format!("{class}::{name}"),
        _ => name,
    };
    if id.len() > MAX_TEST_ID_BYTES {
        return Err(format!(
            "at byte {at}: a test id of {} bytes; at most {MAX_TEST_ID_BYTES}",
            id.len()
        ));
    }
    Ok(id)
}

/// `fail` over `pass` over `skip`.
pub fn worse(a: TestState, b: TestState) -> TestState {
    let rank = |state: TestState| match state {
        TestState::Fail => 3,
        TestState::Pass => 2,
        TestState::Skip => 1,
        TestState::Absent => 0,
    };
    if rank(b) > rank(a) { b } else { a }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn states(pairs: &[(&str, TestState)]) -> Outcomes {
        pairs.iter().map(|(id, s)| ((*id).to_owned(), *s)).collect()
    }

    #[test]
    fn reads_nextest_and_surefire_reports() {
        let nextest = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="5" failures="2" errors="0">
  <testsuite name="reef-lib" tests="5">
    <testcase name="passes" classname="reef-lib::jj" time="0.1"/>
    <testcase name="fails" classname="reef-lib::jj"><failure type="test failure">assert &amp; &#x41;</failure><system-out>out</system-out></testcase>
    <testcase name="flaky" classname="reef-lib::jj"><flakyFailure type="test failure">once</flakyFailure></testcase>
    <testcase name="retried" classname="reef-lib::jj"><failure/><rerunFailure/></testcase>
    <testcase name="ignored" classname="reef-lib::jj"><skipped/></testcase>
  </testsuite>
</testsuites>"#;
        assert_eq!(
            parse(nextest.as_bytes()).unwrap(),
            states(&[
                ("reef-lib::jj::passes", TestState::Pass),
                ("reef-lib::jj::fails", TestState::Fail),
                ("reef-lib::jj::flaky", TestState::Pass),
                ("reef-lib::jj::retried", TestState::Fail),
                ("reef-lib::jj::ignored", TestState::Skip),
            ])
        );
        let surefire = r#"<testsuite name="s"><testcase name="a"><error message="boom"/></testcase><testcase name="b" classname=""></testcase></testsuite>"#;
        assert_eq!(
            parse(surefire.as_bytes()).unwrap(),
            states(&[("a", TestState::Fail), ("b", TestState::Pass)])
        );
        assert_eq!(parse(b"<testsuites/>").unwrap(), Outcomes::new());
    }

    #[test]
    fn duplicates_take_the_worst() {
        let report = r#"<testsuites>
<testsuite><testcase name="x"/><testcase name="y"><skipped/></testcase></testsuite>
<testsuite><testcase name="x"><failure/></testcase><testcase name="y"/></testsuite>
<testsuite><testcase name="x"/><testcase name="y"><skipped/></testcase></testsuite>
</testsuites>"#;
        assert_eq!(
            parse(report.as_bytes()).unwrap(),
            states(&[("x", TestState::Fail), ("y", TestState::Pass)])
        );
    }

    #[test]
    fn refuses_a_doctype_and_unknown_entities() {
        let bomb = r#"<?xml version="1.0"?><!DOCTYPE t [<!ENTITY x "xxxxxxxxxx">]><testsuites><testcase name="&x;"/></testsuites>"#;
        assert!(parse(bomb.as_bytes()).unwrap_err().contains("DOCTYPE"));
        let unknown = r#"<testsuites><testcase name="a&x;b"/></testsuites>"#;
        assert!(parse(unknown.as_bytes()).is_err());
        let unread = r#"<testsuites name="&x;"><testcase name="a"><failure message="&y;"/></testcase></testsuites>"#;
        assert!(parse(unread.as_bytes()).is_err());
        let twice = r#"<testsuites><testcase name="a" name="b"/></testsuites>"#;
        assert!(parse(twice.as_bytes()).is_err());
        let in_text =
            r"<testsuites><testcase name='a'><system-out>&x;</system-out></testcase></testsuites>";
        assert!(
            parse(in_text.as_bytes())
                .unwrap_err()
                .contains("not one XML defines")
        );
        let known = r#"<testsuites><testcase classname="c&lt;d" name="a&amp;b"/></testsuites>"#;
        assert_eq!(
            parse(known.as_bytes()).unwrap(),
            states(&[("c<d::a&b", TestState::Pass)])
        );
    }

    #[test]
    fn bounds() {
        let mut many = String::from("<testsuites>");
        for n in 0..=MAX_TESTS {
            write!(many, "<testcase name=\"t{n}\"/>").unwrap();
        }
        many.push_str("</testsuites>");
        assert_eq!(
            parse(many.as_bytes()).unwrap_err(),
            format!("more than {MAX_TESTS} tests")
        );
        let long = format!(
            "<testsuites><testcase name=\"{}\"/></testsuites>",
            "x".repeat(MAX_TEST_ID_BYTES + 1)
        );
        assert!(parse(long.as_bytes()).unwrap_err().contains("1025 bytes"));
        let exact = format!(
            "<testsuites><testcase classname=\"c\" name=\"{}\"/></testsuites>",
            "x".repeat(MAX_TEST_ID_BYTES - 3)
        );
        assert_eq!(parse(exact.as_bytes()).unwrap().len(), 1);
        assert!(
            parse(b"<testsuites><testcase name=\"\xff\"/></testsuites>")
                .unwrap_err()
                .contains("not UTF-8")
        );
        assert!(
            parse(b"<html><testcase name=\"a\"/></html>")
                .unwrap_err()
                .contains("the root is <html>")
        );
        assert!(
            parse(b"<testsuites><testcase classname=\"c\"/></testsuites>")
                .unwrap_err()
                .contains("no name")
        );
        assert!(parse(b"").unwrap_err().contains("no <testsuites>"));
        assert!(parse(b"<testsuites><testcase name=\"a\">").is_err());
        assert!(
            parse(b"<testsuites/><testsuites/>")
                .unwrap_err()
                .contains("second root")
        );
    }
}
