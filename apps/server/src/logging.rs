//! Logging setup for the `serve` subcommand: stderr output with single-line event encoding.

use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::fmt::format::{
    DefaultFields, Format, FormatEvent, FormatFields, Full, Writer,
};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt as tracing_fmt};

fn filter_or_info<E>(parsed: Result<EnvFilter, E>) -> EnvFilter {
    parsed.unwrap_or_else(|_| EnvFilter::new("info"))
}

struct SingleLine<F> {
    inner: F,
}

impl<F> SingleLine<F> {
    fn new(inner: F) -> Self {
        Self { inner }
    }
}

impl<S, N, F> FormatEvent<S, N> for SingleLine<F>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let mut body = String::new();
        self.inner
            .format_event(ctx, Writer::new(&mut body), event)?;
        let body = body.strip_suffix('\n').unwrap_or(&body);
        write_single_line(&mut writer, body)
    }
}

fn write_single_line(writer: &mut Writer<'_>, body: &str) -> std::fmt::Result {
    let mut safe_start = 0;
    for (index, ch) in body.char_indices() {
        let code = ch as u32;
        let needs_escape = matches!(ch, '\n' | '\r' | '\t' | '\u{7f}')
            || code <= 0x1f
            || (0x80..=0x9f).contains(&code)
            || code == 0x2028
            || code == 0x2029;
        if !needs_escape {
            continue;
        }
        if safe_start < index {
            writer.write_str(&body[safe_start..index])?;
        }
        match ch {
            '\n' => writer.write_str("\\n")?,
            '\r' => writer.write_str("\\r")?,
            '\t' => writer.write_str("\\t")?,
            '\u{7f}' => writer.write_str("\\x7f")?,
            c if (c as u32) <= 0x1f => write!(writer, "\\x{:02x}", c as u32)?,
            c => write!(writer, "\\u{{{:x}}}", c as u32)?,
        }
        safe_start = index + ch.len_utf8();
    }
    if safe_start < body.len() {
        writer.write_str(&body[safe_start..])?;
    }
    writer.write_char('\n')
}

type SingleLineSubscriber<W> =
    tracing_fmt::Subscriber<DefaultFields, SingleLine<Format<Full, ()>>, EnvFilter, W>;

fn build_subscriber<W>(filter: EnvFilter, make_writer: W) -> SingleLineSubscriber<W>
where
    W: for<'writer> tracing_fmt::MakeWriter<'writer> + Send + Sync + 'static,
{
    tracing_fmt::fmt()
        .with_env_filter(filter)
        .with_writer(make_writer)
        .with_ansi(false)
        .with_target(false)
        .without_time()
        .map_event_format(SingleLine::new)
        .finish()
}

pub(crate) fn init() {
    let filter = filter_or_info(EnvFilter::try_from_default_env());
    let _ = build_subscriber(filter, std::io::stderr).try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fmt;
    use std::sync::{Arc, Mutex};

    use tracing::subscriber::with_default;

    #[derive(Clone, Default)]
    struct MemoryWriter(Arc<Mutex<Vec<u8>>>);

    impl MemoryWriter {
        fn clear(&self) {
            self.0.lock().unwrap().clear();
        }

        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    struct MemoryGuard<'a>(std::sync::MutexGuard<'a, Vec<u8>>);

    impl std::io::Write for MemoryGuard<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_fmt::MakeWriter<'a> for MemoryWriter {
        type Writer = MemoryGuard<'a>;

        fn make_writer(&'a self) -> Self::Writer {
            MemoryGuard(self.0.lock().unwrap())
        }
    }

    fn decode_single_event(bytes: &[u8], context: &str) -> String {
        assert!(
            !bytes.is_empty(),
            "{context}: expected log output, got zero bytes"
        );
        let lf_count = bytes.iter().filter(|&&byte| byte == b'\n').count();
        assert_eq!(
            lf_count, 1,
            "{context}: expected exactly one LF in {bytes:?}"
        );
        assert_eq!(
            bytes.last(),
            Some(&b'\n'),
            "{context}: LF must terminate the event: {bytes:?}"
        );
        let body = std::str::from_utf8(&bytes[..bytes.len() - 1]).unwrap_or_else(|error| {
            panic!("{context}: invalid UTF-8 after trailing LF: {error}: {bytes:?}")
        });
        for ch in body.chars() {
            assert!(
                !ch.is_control(),
                "{context}: raw control U+{:04X} in {body:?}",
                ch as u32
            );
            assert!(
                ch != '\u{2028}' && ch != '\u{2029}',
                "{context}: raw Unicode line/paragraph separator U+{:04X} in {body:?}",
                ch as u32
            );
        }
        body.to_owned()
    }

    fn capture_events(filter: EnvFilter, emit: impl FnOnce()) -> Vec<u8> {
        let writer = MemoryWriter::default();
        let subscriber = build_subscriber(filter, writer.clone());
        with_default(subscriber, emit);
        writer.bytes()
    }

    fn emit_one(emit: impl FnOnce()) -> String {
        decode_single_event(&capture_events(EnvFilter::new("trace"), emit), "event")
    }

    struct ControlCase {
        label: &'static str,
        input: &'static str,
        expected: &'static str,
    }

    const ALL_C0_INPUT: &str = "S\x01\x02\x03\x04\x05\x06\x07\x08\x0b\x0c\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1c\x1d\x1e\x1fE";
    const ALL_C0_EXPECTED: &str = r"S\x01\x02\x03\x04\x05\x06\x07\x08\x0b\x0c\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1c\x1d\x1e\x1fE";

    const ALL_C1_INPUT: &str = "S\u{80}\u{81}\u{82}\u{83}\u{84}\u{85}\u{86}\u{87}\u{88}\u{89}\u{8a}\u{8b}\u{8c}\u{8d}\u{8e}\u{8f}\u{90}\u{91}\u{92}\u{93}\u{94}\u{95}\u{96}\u{97}\u{98}\u{99}\u{9a}\u{9b}\u{9c}\u{9d}\u{9e}\u{9f}E";
    const ALL_C1_EXPECTED: &str = r"S\u{80}\u{81}\u{82}\u{83}\u{84}\u{85}\u{86}\u{87}\u{88}\u{89}\u{8a}\u{8b}\u{8c}\u{8d}\u{8e}\u{8f}\u{90}\u{91}\u{92}\u{93}\u{94}\u{95}\u{96}\u{97}\u{98}\u{99}\u{9a}\u{9b}\u{9c}\u{9d}\u{9e}\u{9f}E";

    const CONTROL_CASES: &[ControlCase] = &[
        ControlCase {
            label: "lf",
            input: "\nS\nM\nE\n",
            expected: r"\nS\nM\nE\n",
        },
        ControlCase {
            label: "cr",
            input: "\rS\rM\rE\r",
            expected: r"\rS\rM\rE\r",
        },
        ControlCase {
            label: "crlf",
            input: "\r\nS\r\n\r\nE\r\n",
            expected: r"\r\nS\r\n\r\nE\r\n",
        },
        ControlCase {
            label: "tab",
            input: "\tS\tM\tE\t",
            expected: r"\tS\tM\tE\t",
        },
        ControlCase {
            label: "nul",
            input: "\0S\0M\0E\0",
            expected: r"\x00S\x00M\x00E\x00",
        },
        ControlCase {
            label: "esc",
            input: "\x1bS\x1bM\x1bE\x1b",
            expected: r"\x1bS\x1bM\x1bE\x1b",
        },
        ControlCase {
            label: "all_c0",
            input: ALL_C0_INPUT,
            expected: ALL_C0_EXPECTED,
        },
        ControlCase {
            label: "del",
            input: "\x7fS\x7fM\x7fE\x7f",
            expected: r"\x7fS\x7fM\x7fE\x7f",
        },
        ControlCase {
            label: "all_c1",
            input: ALL_C1_INPUT,
            expected: ALL_C1_EXPECTED,
        },
        ControlCase {
            label: "nel",
            input: "S\u{85}M\u{85}E\u{85}",
            expected: r"S\u{85}M\u{85}E\u{85}",
        },
        ControlCase {
            label: "ls",
            input: "S\u{2028}M\u{2028}E\u{2028}",
            expected: r"S\u{2028}M\u{2028}E\u{2028}",
        },
        ControlCase {
            label: "ps",
            input: "S\u{2029}M\u{2029}E\u{2029}",
            expected: r"S\u{2029}M\u{2029}E\u{2029}",
        },
        ControlCase {
            label: "continuous",
            input: "X\n\r\t\0\x1b\x01\x7f\u{80}\u{85}\u{2028}\u{2029}Z",
            expected: r"X\n\r\t\x00\x1b\x01\x7f\u{80}\u{85}\u{2028}\u{2029}Z",
        },
    ];

    macro_rules! check_display_field {
        ($field:ident, $level:ident, $level_name:expr) => {{
            let writer = MemoryWriter::default();
            let subscriber = build_subscriber(EnvFilter::new("trace"), writer.clone());
            with_default(subscriber, || {
                for case in CONTROL_CASES {
                    writer.clear();
                    tracing::$level!($field = %case.input, "{}", case.label);
                    let context = format!(
                        "{} {} {}",
                        $level_name,
                        stringify!($field),
                        case.label
                    );
                    let body = decode_single_event(&writer.bytes(), &context);
                    assert!(
                        body.contains($level_name),
                        "{context}: missing level in {body:?}"
                    );
                    let expected = format!("{}={}", stringify!($field), case.expected);
                    assert_eq!(
                        body.matches(&expected).count(),
                        1,
                        "{context}: missing field value {expected:?} in {body:?}"
                    );
                    assert!(
                        body.contains(case.label),
                        "{context}: missing message {} in {body:?}",
                        case.label
                    );
                }
            });
        }};
    }

    macro_rules! check_level {
        ($level:ident, $level_name:expr) => {{
            let writer = MemoryWriter::default();
            let subscriber = build_subscriber(EnvFilter::new("trace"), writer.clone());
            with_default(subscriber, || {
                tracing::$level!(
                    bot_id = %"level\ncontrol\r\u{2028}\u{2029}",
                    "level marker {}",
                    $level_name
                );
            });
            let context = format!("level {}", $level_name);
            let body = decode_single_event(&writer.bytes(), &context);
            assert!(body.contains($level_name), "{context}: missing level in {body:?}");
            assert!(
                body.contains(r"bot_id=level\ncontrol\r\u{2028}\u{2029}"),
                "{context}: control field not escaped in {body:?}"
            );
        }};
    }

    #[test]
    fn display_fields_are_single_line() {
        check_display_field!(bot_id, info, "INFO");
        check_display_field!(session_id, info, "INFO");
        check_display_field!(request_id, info, "INFO");
        check_display_field!(interaction_id, info, "INFO");
        check_display_field!(environment_id, info, "INFO");
        check_display_field!(instance_id, info, "INFO");
        check_display_field!(action, info, "INFO");
        check_display_field!(delegation_id, info, "INFO");
        check_display_field!(cancel_id, info, "INFO");
        check_display_field!(queue_id, info, "INFO");
        check_display_field!(call_digest, info, "INFO");
        check_display_field!(parent_digest, info, "INFO");

        check_level!(error, "ERROR");
        check_level!(warn, "WARN");
        check_level!(info, "INFO");
        check_level!(debug, "DEBUG");
        check_level!(trace, "TRACE");

        let body = emit_one(|| {
            tracing::info!(
                bot_id = %"bot\nvalue",
                request_id = %"req\rvalue",
                "multi-field marker"
            );
        });
        let message = body
            .find("multi-field marker")
            .unwrap_or_else(|| panic!("missing message in {body:?}"));
        let bot = body
            .find("bot_id=bot\\nvalue")
            .unwrap_or_else(|| panic!("missing bot_id field in {body:?}"));
        let request = body
            .find("request_id=req\\rvalue")
            .unwrap_or_else(|| panic!("missing request_id field in {body:?}"));
        assert!(
            message < bot && bot < request,
            "field order changed: {body:?}"
        );
        assert_eq!(body.matches("bot_id=").count(), 1);
        assert_eq!(body.matches("request_id=").count(), 1);
    }

    #[derive(Debug)]
    struct LeafError(&'static str);

    impl fmt::Display for LeafError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(self.0)
        }
    }

    impl std::error::Error for LeafError {}

    #[derive(Debug)]
    struct OuterError {
        message: &'static str,
        source: LeafError,
    }

    impl fmt::Display for OuterError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(self.message)
        }
    }

    impl std::error::Error for OuterError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.source)
        }
    }

    struct MultiPartDisplay;

    impl fmt::Display for MultiPartDisplay {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("part one")?;
            formatter.write_str("\n")?;
            formatter.write_str("part two\r")
        }
    }

    struct RawDebug;

    impl fmt::Debug for RawDebug {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("raw debug\nbody")
        }
    }

    #[test]
    fn event_body_and_terminator_are_separate() {
        let body = emit_one(|| {
            tracing::info!(target: "other_target", "prefix {} suffix", "interp\nvalue");
        });
        assert!(
            body.contains("prefix interp\\nvalue suffix"),
            "message: {body:?}"
        );
        assert!(
            !body.contains("other_target"),
            "target should be hidden: {body:?}"
        );

        let body = emit_one(|| {
            tracing::info!(plain = "line1\nline2", "normal string marker");
        });
        assert!(
            body.contains("plain=\"line1\\nline2\""),
            "normal string changed: {body:?}"
        );

        let body = emit_one(|| {
            tracing::info!(quoted = ?"line1\r\nline2", "debug string marker");
        });
        assert!(
            body.contains("quoted=\"line1\\r\\nline2\""),
            "debug string changed: {body:?}"
        );

        let body = emit_one(|| {
            tracing::info!(display = %MultiPartDisplay, "multi-part display marker");
        });
        assert!(
            body.contains("display=part one\\npart two\\r"),
            "multi-part display not escaped: {body:?}"
        );

        let body = emit_one(|| {
            tracing::info!(debug = ?RawDebug, "raw debug marker");
        });
        assert!(
            body.contains("debug=raw debug\\nbody"),
            "custom debug not escaped: {body:?}"
        );

        let body = emit_one(|| {
            let error = OuterError {
                message: "outer\nerror",
                source: LeafError("inner\r\nsource"),
            };
            tracing::error!(
                error = &error as &(dyn std::error::Error + 'static),
                "error chain marker"
            );
        });
        assert!(
            body.contains("error=outer\\nerror"),
            "error display not escaped: {body:?}"
        );
        assert!(
            body.contains("error.sources=[inner\\r\\nsource]"),
            "error source not escaped: {body:?}"
        );

        let body = emit_one(|| {
            let span = tracing::info_span!("span_context", span_id = %"span\nvalue");
            let _entered = span.enter();
            tracing::info!(request_id = %"req\rvalue", "span event marker");
        });
        assert!(
            body.contains("span_context{span_id=span\\nvalue}:"),
            "span field not escaped: {body:?}"
        );
        assert!(
            body.contains("request_id=req\\rvalue"),
            "span event field not escaped: {body:?}"
        );

        let body = emit_one(|| {
            tracing::info!("tail-cr\r");
        });
        assert!(body.ends_with("tail-cr\\r"), "trailing CR: {body:?}");

        let body = emit_one(|| {
            tracing::info!("tail-lf\n");
        });
        assert!(body.ends_with("tail-lf\\n"), "trailing LF: {body:?}");

        let body = emit_one(|| {
            tracing::info!("tail-multi\n\n\n");
        });
        assert!(
            body.ends_with("tail-multi\\n\\n\\n"),
            "consecutive trailing LF: {body:?}"
        );

        let body = emit_one(|| {
            tracing::info!("tail-crlf\r\n");
        });
        assert!(body.ends_with("tail-crlf\\r\\n"), "trailing CRLF: {body:?}");

        let body = emit_one(|| {
            tracing::info!(tail = %"field-tail\r");
        });
        assert!(
            body.ends_with("tail=field-tail\\r"),
            "trailing field CR: {body:?}"
        );

        let bytes = capture_events(EnvFilter::new("trace"), || {
            tracing::info!(seq = 1, "event-one\nbody");
            tracing::info!(seq = 2, "event-two\rbody");
        });
        let expected_events: [&[u8]; 2] = [
            b" INFO event-one\\nbody seq=1\n",
            b" INFO event-two\\rbody seq=2\n",
        ];
        let expected = expected_events.concat();
        assert_eq!(
            bytes,
            expected,
            "multi-event output mismatch: got {:?}",
            String::from_utf8_lossy(&bytes)
        );

        struct FailingDisplay;

        impl fmt::Display for FailingDisplay {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("PARTIAL-EVENT-BODY")?;
                Err(fmt::Error)
            }
        }

        let bytes = capture_events(EnvFilter::new("trace"), || {
            tracing::error!(value = %FailingDisplay, "failure-marker");
        });
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("PARTIAL-EVENT-BODY"),
            "partial body leaked on format failure: {text:?}"
        );
        assert!(
            !text.contains("failure-marker"),
            "failed event body leaked: {text:?}"
        );
    }

    fn reference_subscriber(
        filter: EnvFilter,
        writer: MemoryWriter,
    ) -> impl tracing::Subscriber + Send + Sync + 'static {
        tracing_fmt::fmt()
            .with_env_filter(filter)
            .with_writer(writer)
            .with_ansi(false)
            .with_target(false)
            .without_time()
            .finish()
    }

    fn assert_stable(emit: impl Fn()) -> String {
        let produced = MemoryWriter::default();
        let reference = MemoryWriter::default();
        with_default(
            build_subscriber(EnvFilter::new("trace"), produced.clone()),
            &emit,
        );
        with_default(
            reference_subscriber(EnvFilter::new("trace"), reference.clone()),
            emit,
        );
        let produced_bytes = produced.bytes();
        let reference_bytes = reference.bytes();
        assert_eq!(
            produced_bytes,
            reference_bytes,
            "normal text bytes changed: produced={:?} reference={:?}",
            String::from_utf8_lossy(&produced_bytes),
            String::from_utf8_lossy(&reference_bytes)
        );
        decode_single_event(&produced_bytes, "stable event")
    }

    const REQUEST_ID_16: &str = "0123456789abcdef";
    const REQUEST_ID_128: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const INSTANCE_ID_64: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const MULTIBYTE_UNIT: &str = "中文😀";
    const MULTIBYTE_REPEAT: usize = 256;

    #[test]
    fn normal_text_is_byte_stable() {
        let body = assert_stable(|| {
            tracing::info!(
                number = 42_i64,
                negative = -7_i64,
                enabled = true,
                error_kind = "bot_not_found",
                quoted = "say \"hi\"",
                debug_escaped = ?"tab\there\nnewline",
                literal_backslash_n = "back\\nslash",
                percent = %"100% done",
                chinese = "中文",
                combining = "e\u{301}",
                emoji = "😀",
                empty = "",
                "rate 50% 数字 42 true"
            );
        });
        assert!(body.contains("number=42"), "{body:?}");
        assert!(body.contains("negative=-7"), "{body:?}");
        assert!(body.contains("enabled=true"), "{body:?}");
        assert!(body.contains("error_kind=\"bot_not_found\""), "{body:?}");
        assert!(body.contains("quoted=\"say \\\"hi\\\"\""), "{body:?}");
        assert!(
            body.contains("debug_escaped=\"tab\\there\\nnewline\""),
            "{body:?}"
        );
        assert!(
            body.contains("literal_backslash_n=\"back\\\\nslash\""),
            "{body:?}"
        );
        assert!(body.contains("percent=100% done"), "{body:?}");
        assert!(body.contains("chinese=\"中文\""), "{body:?}");
        assert!(body.contains("combining=\"e\\u{301}\""), "{body:?}");
        assert!(body.contains("emoji=\"😀\""), "{body:?}");
        assert!(body.contains("empty=\"\""), "{body:?}");
        assert!(body.contains("rate 50% 数字 42 true"), "{body:?}");

        let body = assert_stable(|| {
            tracing::info!(request_id = %REQUEST_ID_16, "request-id-16");
        });
        assert_eq!(body.matches("request_id=0123456789abcdef").count(), 1);
        let body = assert_stable(|| {
            tracing::info!(request_id = %REQUEST_ID_128, "request-id-128");
        });
        assert_eq!(body.matches(REQUEST_ID_128).count(), 1);
        let body = assert_stable(|| {
            tracing::info!(instance_id = %"x", "instance-id-1");
        });
        assert_eq!(body.matches("instance_id=x").count(), 1);
        let body = assert_stable(|| {
            tracing::info!(instance_id = %INSTANCE_ID_64, "instance-id-64");
        });
        assert_eq!(body.matches(INSTANCE_ID_64).count(), 1);
        assert_eq!(REQUEST_ID_16.len(), 16);
        assert_eq!(REQUEST_ID_128.len(), 128);
        assert_eq!(INSTANCE_ID_64.len(), 64);

        let long_safe = format!("首{}尾", MULTIBYTE_UNIT.repeat(MULTIBYTE_REPEAT));
        let body = assert_stable(|| {
            tracing::info!(long_safe = %long_safe, "long-safe-marker");
        });
        assert_eq!(body.matches(&long_safe).count(), 1);

        let long_input = format!("首{}\\n尾", MULTIBYTE_UNIT.repeat(MULTIBYTE_REPEAT));
        let expected_value = long_input.clone();
        let body = emit_one(|| {
            tracing::info!(long = %long_input, "long-multibyte-marker");
        });
        assert!(
            body.starts_with(" INFO long-multibyte-marker long="),
            "long field prefix changed: {body:?}"
        );
        let field_start = body
            .find("long=")
            .unwrap_or_else(|| panic!("missing long field in {body:?}"))
            + "long=".len();
        assert_eq!(&body[field_start..], expected_value);
        assert_eq!(body.len() - field_start, expected_value.len());
        assert_eq!(
            body.len(),
            field_start + expected_value.len(),
            "long multibyte byte count changed"
        );

        let long_escaped_input = format!("首{}\\n\"尾", MULTIBYTE_UNIT.repeat(MULTIBYTE_REPEAT));
        let expected_debug = format!(
            "\"首{}\\\\n\\\"尾\"",
            MULTIBYTE_UNIT.repeat(MULTIBYTE_REPEAT)
        );
        let body = assert_stable(|| {
            tracing::info!(long_escaped = long_escaped_input, "long-escaped-marker");
        });
        assert!(
            body.starts_with(" INFO long-escaped-marker long_escaped="),
            "long escaped prefix changed: {body:?}"
        );
        let field_start = body
            .find("long_escaped=")
            .unwrap_or_else(|| panic!("missing long_escaped field in {body:?}"))
            + "long_escaped=".len();
        assert_eq!(&body[field_start..], expected_debug);
        assert_eq!(body.len() - field_start, expected_debug.len());
    }

    fn capture_with_filter(filter: EnvFilter, emit: impl Fn()) -> Vec<u8> {
        let writer = MemoryWriter::default();
        let subscriber = build_subscriber(filter, writer.clone());
        with_default(subscriber, emit);
        writer.bytes()
    }

    #[test]
    fn filter_and_output_contract() {
        let emit_levels = || {
            tracing::error!(target: "filter_target", marker = "error-line", "ERROR-MARKER");
            tracing::warn!(target: "filter_target", marker = "warn-line", "WARN-MARKER");
            tracing::info!(target: "filter_target", marker = "info-line", "INFO-MARKER");
            tracing::debug!(target: "filter_target", marker = "debug-line", "DEBUG-MARKER");
            tracing::trace!(target: "filter_target", marker = "trace-line", "TRACE-MARKER");
        };
        let info = capture_with_filter(EnvFilter::new("info"), emit_levels);
        let trace = capture_with_filter(EnvFilter::new("trace"), emit_levels);
        let info_text = String::from_utf8(info.clone()).unwrap();
        let trace_text = String::from_utf8(trace.clone()).unwrap();
        assert_eq!(info.iter().filter(|&&byte| byte == b'\n').count(), 3);
        assert_eq!(trace.iter().filter(|&&byte| byte == b'\n').count(), 5);
        assert!(info_text.contains("ERROR-MARKER"));
        assert!(info_text.contains("WARN-MARKER"));
        assert!(info_text.contains("INFO-MARKER"));
        assert!(!info_text.contains("DEBUG-MARKER"));
        assert!(!info_text.contains("TRACE-MARKER"));
        assert!(trace_text.contains("DEBUG-MARKER"));
        assert!(trace_text.contains("TRACE-MARKER"));
        assert!(trace.starts_with(&info));
        assert!(!trace_text.contains("filter_target"));

        let unset = EnvFilter::builder()
            .with_env_var("CLOWDER_TEST_UNSET_RUST_LOG_151")
            .try_from_env();
        assert!(unset.is_err());
        let default_filter = filter_or_info(unset);
        let invalid_filter = filter_or_info(Err::<EnvFilter, _>(
            EnvFilter::try_new("=invalid[").unwrap_err(),
        ));
        for (label, filter) in [("default", default_filter), ("invalid", invalid_filter)] {
            let bytes = capture_with_filter(filter, emit_levels);
            let text = String::from_utf8(bytes.clone()).unwrap();
            assert_eq!(
                bytes.iter().filter(|&&byte| byte == b'\n').count(),
                3,
                "{label}: {text:?}"
            );
            assert!(text.contains("ERROR-MARKER"), "{label}: {text:?}");
            assert!(text.contains("WARN-MARKER"), "{label}: {text:?}");
            assert!(text.contains("INFO-MARKER"), "{label}: {text:?}");
            assert!(!text.contains("DEBUG-MARKER"), "{label}: {text:?}");
            assert!(!text.contains("TRACE-MARKER"), "{label}: {text:?}");
        }

        let bytes = capture_with_filter(EnvFilter::new("allowed_target=info"), || {
            tracing::info!(target: "allowed_target", "ALLOWED-TARGET");
            tracing::info!(target: "denied_target", "DENIED-TARGET");
        });
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("ALLOWED-TARGET"), "{text:?}");
        assert!(!text.contains("DENIED-TARGET"), "{text:?}");

        let bytes = capture_with_filter(EnvFilter::new("trace"), || {
            tracing::info!(target: "hidden_target_151", value = %"plain", "no-decoration");
        });
        let body = decode_single_event(&bytes, "output contract");
        assert!(body.starts_with(" INFO "), "{body:?}");
        assert!(body.contains("value=plain"), "{body:?}");
        assert!(body.contains("no-decoration"), "{body:?}");
        assert!(!body.contains("hidden_target_151"), "{body:?}");
        assert!(!body.contains("clowder_server"), "{body:?}");
        assert!(!body.contains('\u{1b}'), "{body:?}");
        assert!(!body.contains("\\x1b"), "{body:?}");
    }
}
