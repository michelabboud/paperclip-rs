//! One log record and one span as OTLP has them, to see whether a receiver
//! takes any, and what it says about them (P101). Field numbers are those of
//! `opentelemetry-proto` 1; no more of it is needed here.

use serde_json::Value;

/// What is told, each as its own request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signal {
    Logs,
    Traces,
}

/// What the record and the span say.
pub(crate) struct Sample<'a> {
    pub service: &'a str,
    pub scope: (&'a str, &'a str),
    pub name: &'a str,
    pub body: &'a str,
    pub attributes: &'a [(&'a str, String)],
    pub trace: [u8; 16],
    pub span: [u8; 8],
    pub nanos: u64,
}

const VARINT: u8 = 0;
const FIXED64: u8 = 1;
const BYTES: u8 = 2;
const FIXED32: u8 = 5;
/// The trace is to be kept.
const SAMPLED: u32 = 1;
const SEVERITY_INFO: u64 = 9;
const KIND_INTERNAL: u64 = 1;
const STATUS_OK: u64 = 1;

fn varint(into: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        into.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    into.push(value as u8);
}

fn tag(into: &mut Vec<u8>, field: u8, kind: u8) {
    varint(into, u64::from(field) << 3 | u64::from(kind));
}

fn number(into: &mut Vec<u8>, field: u8, value: u64) {
    tag(into, field, VARINT);
    varint(into, value);
}

fn bytes(into: &mut Vec<u8>, field: u8, value: &[u8]) {
    tag(into, field, BYTES);
    varint(into, value.len() as u64);
    into.extend_from_slice(value);
}

fn fixed64(into: &mut Vec<u8>, field: u8, value: u64) {
    tag(into, field, FIXED64);
    into.extend_from_slice(&value.to_le_bytes());
}

fn fixed32(into: &mut Vec<u8>, field: u8, value: u32) {
    tag(into, field, FIXED32);
    into.extend_from_slice(&value.to_le_bytes());
}

/// `AnyValue` with a text.
fn any(text: &str) -> Vec<u8> {
    let mut value = Vec::new();
    bytes(&mut value, 1, text.as_bytes());
    value
}

fn attribute(into: &mut Vec<u8>, field: u8, (name, text): (&str, &str)) {
    let mut one = Vec::new();
    bytes(&mut one, 1, name.as_bytes());
    bytes(&mut one, 2, &any(text));
    bytes(into, field, &one);
}

fn log_record(of: &Sample<'_>) -> Vec<u8> {
    let mut log = Vec::new();
    fixed64(&mut log, 1, of.nanos);
    number(&mut log, 2, SEVERITY_INFO);
    bytes(&mut log, 3, b"INFO");
    bytes(&mut log, 5, &any(of.body));
    for (name, text) in of.attributes {
        attribute(&mut log, 6, (name, text));
    }
    fixed32(&mut log, 8, SAMPLED);
    bytes(&mut log, 9, &of.trace);
    bytes(&mut log, 10, &of.span);
    fixed64(&mut log, 11, of.nanos);
    log
}

fn span(of: &Sample<'_>) -> Vec<u8> {
    let mut span = Vec::new();
    bytes(&mut span, 1, &of.trace);
    bytes(&mut span, 2, &of.span);
    bytes(&mut span, 5, of.name.as_bytes());
    number(&mut span, 6, KIND_INTERNAL);
    fixed64(&mut span, 7, of.nanos);
    fixed64(&mut span, 8, of.nanos);
    for (name, text) in of.attributes {
        attribute(&mut span, 9, (name, text));
    }
    let mut status = Vec::new();
    number(&mut status, 3, STATUS_OK);
    bytes(&mut span, 15, &status);
    fixed32(&mut span, 16, SAMPLED);
    span
}

/// The request that brings it.
pub(crate) fn request(signal: Signal, of: &Sample<'_>) -> Vec<u8> {
    let mut resource = Vec::new();
    attribute(&mut resource, 1, ("service.name", of.service));
    for (name, text) in of.attributes {
        attribute(&mut resource, 1, (name, text));
    }
    let mut scope = Vec::new();
    bytes(&mut scope, 1, of.scope.0.as_bytes());
    bytes(&mut scope, 2, of.scope.1.as_bytes());
    let mut scoped = Vec::new();
    bytes(&mut scoped, 1, &scope);
    let one = match signal {
        Signal::Logs => log_record(of),
        Signal::Traces => span(of),
    };
    bytes(&mut scoped, 2, &one);
    let mut all = Vec::new();
    bytes(&mut all, 1, &resource);
    bytes(&mut all, 2, &scoped);
    let mut request = Vec::new();
    bytes(&mut request, 1, &all);
    request
}

/// One field of a message, and what is left after it.
enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Other,
}

fn take_varint(from: &mut &[u8]) -> Option<u64> {
    let mut value = 0_u64;
    for place in 0..10 {
        let (first, rest) = from.split_first()?;
        *from = rest;
        value |= u64::from(first & 0x7f).checked_shl(place * 7)?;
        if first & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn take_field<'a>(from: &mut &'a [u8]) -> Option<(u64, Field<'a>)> {
    let head = take_varint(from)?;
    let mut skip = |count: usize| -> Option<&'a [u8]> {
        let (taken, rest) = from.split_at_checked(count)?;
        *from = rest;
        Some(taken)
    };
    let field = match (head & 7) as u8 {
        FIXED64 => skip(8).map(|_| Field::Other)?,
        FIXED32 => skip(4).map(|_| Field::Other)?,
        VARINT => Field::Number(take_varint(from)?),
        BYTES => {
            let size = usize::try_from(take_varint(from)?).ok()?;
            let (taken, rest) = from.split_at_checked(size)?;
            *from = rest;
            Field::Bytes(taken)
        }
        _ => return None,
    };
    Some((head >> 3, field))
}

/// How many records the receiver did not take, as protobuf says it. None when
/// that is no answer of this kind.
fn rejected_in_bytes(mut answer: &[u8]) -> Option<u64> {
    let mut rejected = 0;
    while !answer.is_empty() {
        if let (1, Field::Bytes(mut partial)) = take_field(&mut answer)? {
            while !partial.is_empty() {
                if let (1, Field::Number(count)) = take_field(&mut partial)? {
                    rejected = count;
                }
            }
        }
    }
    Some(rejected)
}

fn rejected_in_json(signal: Signal, answer: &[u8]) -> Option<u64> {
    let answer: Value = serde_json::from_slice(answer).ok()?;
    let partial = match answer.as_object()?.get("partialSuccess") {
        None => return Some(0),
        Some(partial) => partial.as_object()?,
    };
    let name = match signal {
        Signal::Logs => "rejectedLogRecords",
        Signal::Traces => "rejectedSpans",
    };
    match partial.get(name) {
        None => Some(0),
        Some(Value::String(count)) => count.parse().ok(),
        Some(count) => count.as_u64(),
    }
}

/// No receiver gets more than this at once, so it cannot turn down more.
const MOST_REJECTED: u64 = 1 << 53;

/// How many records the receiver did not take. `kind` is what it says that its
/// answer is.
pub(crate) fn rejected(signal: Signal, kind: Option<&str>, answer: &[u8]) -> Option<u64> {
    let kind = kind.and_then(|kind| kind.split(';').next()).map(str::trim);
    let count = match kind {
        Some("application/json") if answer.is_empty() => 0,
        Some("application/json") => rejected_in_json(signal, answer)?,
        Some("application/x-protobuf") => rejected_in_bytes(answer)?,
        None if answer.is_empty() => 0,
        _ => return None,
    };
    (count < MOST_REJECTED).then_some(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(attributes: &[(&'static str, String)], signal: Signal) -> Vec<u8> {
        let of = Sample {
            service: "s",
            scope: ("c", "1"),
            name: "n",
            body: "b",
            attributes,
            trace: [1; 16],
            span: [2; 8],
            nanos: 3,
        };
        request(signal, &of)
    }

    /// The parts of a message with that number.
    fn parts(mut from: &[u8], wanted: u64) -> Vec<Vec<u8>> {
        let mut found = Vec::new();
        while !from.is_empty() {
            let (field, value) = take_field(&mut from).unwrap();
            if let (true, Field::Bytes(bytes)) = (field == wanted, value) {
                found.push(bytes.to_vec());
            }
        }
        found
    }

    #[test]
    fn a_request_has_one_record_with_its_attributes() {
        let long = "x".repeat(300);
        let attributes = [("a", long.clone())];
        for (signal, text, own) in [(Signal::Logs, 5, 6), (Signal::Traces, 5, 9)] {
            let request = sample(&attributes, signal);
            let all = parts(&request, 1);
            assert_eq!(all.len(), 1);
            let resource = &parts(&all[0], 1)[0];
            let names = parts(resource, 1);
            assert_eq!(parts(&names[0], 1), [b"service.name"]);
            assert_eq!(names.len(), 2);
            let scoped = &parts(&all[0], 2)[0];
            assert_eq!(parts(&parts(scoped, 1)[0], 1), [b"c"]);
            let one = &parts(scoped, 2)[0];
            let said = match signal {
                Signal::Logs => parts(&parts(one, text)[0], 1),
                Signal::Traces => parts(one, text),
            };
            assert_eq!(said, [if signal == Signal::Logs { b"b" } else { b"n" }]);
            let value = &parts(&parts(one, own)[0], 2)[0];
            assert_eq!(parts(value, 1), [long.as_bytes()]);
        }
    }

    #[test]
    fn what_a_receiver_did_not_take_is_counted() {
        let (json, proto) = (
            Some("application/json; charset=utf-8"),
            "application/x-protobuf",
        );
        let logs = |kind, answer: &[u8]| rejected(Signal::Logs, kind, answer);
        assert_eq!(logs(None, b""), Some(0));
        assert_eq!(logs(Some(proto), b""), Some(0));
        // partial_success { rejected_log_records: 300, error_message: "no" }
        let partial = [0x0a, 7, 0x08, 0xac, 0x02, 0x12, 2, b'n', b'o'];
        assert_eq!(logs(Some(proto), &partial), Some(300));
        assert_eq!(logs(Some(proto), &partial[..5]), None);
        assert_eq!(logs(Some(proto), &[0xff; 12]), None);
        assert_eq!(logs(json, b"{}"), Some(0));
        let two = br#"{"partialSuccess":{"rejectedLogRecords":"2"}}"#;
        assert_eq!(logs(json, two), Some(2));
        assert_eq!(rejected(Signal::Traces, json, two), Some(0));
        for wrong in [
            "[]",
            r#"{"partialSuccess":[]}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":-1}}"#,
            "<html>",
        ] {
            assert_eq!(logs(json, wrong.as_bytes()), None, "{wrong}");
        }
        assert_eq!(logs(Some("text/html"), b""), None);
        assert_eq!(logs(None, b"ok"), None);
    }
}
