//! Gemini provider rules in the pure core: identity, config, wording, CLI command and reply,
//! conversation decoding, and prices.

mod protobuf_encoder;

use chrono::{DateTime, TimeZone, Utc};
use claudemonitor_core::cli_command::{format_command_line, gemini_cli_arguments, parse_cli_reply};
use claudemonitor_core::config::{Config, DEFAULT_TOML};
use claudemonitor_core::gemini_log::{
    ConversationRows, IndexedBlob, file_uri_to_path, merge_gemini_records,
    parse_gemini_conversation,
};
use claudemonitor_core::models::{EffortLevel, FetchError, ProviderId, UsageRecord};
use claudemonitor_core::protobuf::Message;
use claudemonitor_core::session_pricing::{antigravity_rate_model, price_usage};
use claudemonitor_core::wording::{error_display, provider_heading};
use protobuf_encoder::{
    GenerationFixture, StepFixture, bytes_field, generation_blob, number_field, step_blob,
    text_field, trajectory_blob, usage_blob,
};

const STEP_SECONDS: u64 = 1_798_600_000;
const TRAJECTORY_SECONDS: u64 = 1_798_500_000;

fn at(seconds: u64) -> DateTime<Utc> {
    Utc.timestamp_opt(seconds as i64, 0).unwrap()
}

fn file_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 9, 0, 0).unwrap()
}

fn row(index: i64, data: Vec<u8>) -> IndexedBlob {
    IndexedBlob { index, data }
}

fn parse(rows: &ConversationRows) -> Vec<UsageRecord> {
    parse_gemini_conversation(rows, "session-1", file_time()).expect("valid conversation")
}

/// One request as `agy` saves it: the generation row has the model, the step row has the time.
fn one_request() -> ConversationRows {
    let usage = usage_blob(1532, 100, 40, 500, "request-1");
    ConversationRows {
        generations: vec![row(
            0,
            generation_blob(&GenerationFixture {
                model_id: 1532,
                model_name: "gemini-4-neon",
                usage: usage.clone(),
                retries: vec![usage.clone()],
            }),
        )],
        steps: vec![row(
            3,
            step_blob(&StepFixture {
                seconds: STEP_SECONDS,
                usage,
            }),
        )],
        trajectory: Some(trajectory_blob(
            TRAJECTORY_SECONDS,
            "file:///c%3A/Users/dev/my%20repo",
        )),
    }
}

// ----- identity, config, wording -----

#[test]
fn gemini_is_the_third_provider_and_is_off_by_default() {
    assert_eq!(
        ProviderId::ALL,
        [ProviderId::Claude, ProviderId::Codex, ProviderId::Gemini]
    );
    assert_eq!(ProviderId::from_key("gemini"), Some(ProviderId::Gemini));
    assert_eq!(ProviderId::Gemini.key(), "gemini");
    assert_eq!(ProviderId::Gemini.label(), "Gemini");
    assert_eq!(ProviderId::Gemini.cli_executable(), "agy");
    assert!(ProviderId::Gemini.usage_url().starts_with("https://"));

    let config = Config::default();
    assert_eq!(config, Config::from_toml_lenient(DEFAULT_TOML));
    let gemini = config.provider(ProviderId::Gemini);
    assert!(!gemini.enabled);
    assert!(gemini.renew_token);
    // `agy` has no lean mode, so a wake costs real allowance. The user has to ask for it.
    assert!(!gemini.wake_session);
}

#[test]
fn old_config_without_a_gemini_section_keeps_gemini_off() {
    let config = Config::from_toml_lenient("[claude]\nenabled = true\n");
    assert_eq!(config.gemini, Config::default().gemini);

    let edited = Config::from_toml_lenient(
        "[gemini]\nenabled = true\nmodel = \"gemini-4-hydrogen\"\ncooldown_seconds = 1\n",
    );
    assert!(edited.gemini.enabled);
    assert_eq!(edited.gemini.model, "gemini-4-hydrogen");
    assert_eq!(
        edited.gemini.cooldown_seconds, 60,
        "clamped like the others"
    );
}

#[test]
fn the_old_refresh_switch_does_not_turn_on_gemini_wakes() {
    let config = Config::from_toml_lenient("[session_refresh]\nenabled = true\n");
    assert!(config.claude.wake_session);
    assert!(!config.gemini.wake_session);
}

#[test]
fn gemini_errors_name_the_antigravity_cli() {
    assert_eq!(provider_heading(ProviderId::Gemini), "Gemini usage");
    let missing = error_display(FetchError::NoCredentials, ProviderId::Gemini, "2m", false);
    assert_eq!(missing.short_taskbar_label, "not logged in");
    assert_eq!(
        missing.tooltip_sentence,
        "Gemini credentials not found — run agy and log in"
    );
}

// ----- CLI command and reply -----

#[test]
fn gemini_command_is_one_safe_line_that_ends_with_the_prompt() {
    // `agy` rejects `--effort` for some models, so only a chosen effort is passed.
    let args = gemini_cli_arguments(" gemini-4-hydrogen ", EffortLevel::Default);
    assert_eq!(
        args,
        [
            "--output-format",
            "json",
            "--mode",
            "plan",
            "--disable-slash-commands",
            "--no-server",
            "--model",
            "gemini-4-hydrogen",
            "--print",
            "hi",
        ]
    );
    let line = format_command_line(ProviderId::Gemini, "", EffortLevel::High, &[]);
    assert_eq!(
        line,
        "agy --output-format json --mode plan --disable-slash-commands --no-server --effort high --print hi"
    );
}

#[test]
fn gemini_reply_reads_success_failure_and_unreadable_output() {
    let parse = |code, out: &str, err: &str| parse_cli_reply(ProviderId::Gemini, code, out, err);

    let ok = parse(
        0,
        r#"{"conversation_id":"c1","status":"SUCCESS","response":" Hello! \n","num_turns":1,"usage":{"input_tokens":900,"output_tokens":5,"thinking_tokens":7,"cache_read_tokens":100,"total_tokens":1012}}"#,
        "",
    );
    assert!(ok.succeeded);
    assert_eq!(ok.reply_text, "Hello!");
    assert_eq!((ok.input_tokens, ok.output_tokens), (Some(900), Some(5)));
    assert_eq!(ok.cost_usd, None);

    // This is the reply of agy 1.6.4 to an unknown model.
    let failed = parse(
        1,
        r#"{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection","usage":{"input_tokens":0}}"#,
        "error: something else",
    );
    assert!(!failed.succeeded);
    assert_eq!(failed.detail, "invalid model selection");

    let not_json = parse(1, "", "Error: Please sign in\n");
    assert!(!not_json.succeeded);
    assert_eq!(not_json.detail, "Error: Please sign in");

    let garbage = parse(0, "hello", "");
    assert_eq!(
        garbage.detail,
        "The Gemini CLI printed a reply that could not be read."
    );
}

// ----- protobuf -----

#[test]
fn protobuf_reads_every_wire_type_and_skips_fixed_fields() {
    let mut data = number_field(1, 300);
    data.extend([(2 << 3) | 1, 0, 0, 0, 0, 0, 0, 0, 0]); // fixed64
    data.extend([(3 << 3) | 5, 0, 0, 0, 0]); // fixed32
    data.extend(text_field(4, " name "));
    data.extend(bytes_field(5, &number_field(1, 7)));
    data.extend(bytes_field(5, &number_field(1, 8)));

    let message = Message::parse(&data).unwrap();
    assert_eq!(message.number(1), 300);
    assert_eq!(message.number(99), 0, "a missing number is zero");
    assert_eq!(message.text(4), "name");
    assert_eq!(
        message.nested(5).unwrap().number(1),
        8,
        "the last value wins"
    );
    assert_eq!(message.repeated(5).count(), 2);
    assert_eq!(message.nested(98).unwrap().number(1), 0);
}

#[test]
fn protobuf_rejects_damaged_data() {
    let truncated_text = &text_field(1, "hello")[..4];
    let endless_varint = [
        0x08u8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
    ];
    for bad in [
        truncated_text,
        &[0x08][..],       // number without a value
        &[0x09, 1, 2][..], // short fixed64
        &[0x00, 1][..],    // field number zero
        &[0x0b][..],       // group, which is not supported
        &endless_varint[..],
    ] {
        assert!(Message::parse(bad).is_err(), "{bad:?}");
    }
}

// ----- conversation decoding -----

#[test]
fn the_copies_of_one_request_become_one_record_with_model_time_and_project() {
    let records = parse(&one_request());
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.provider, ProviderId::Gemini);
    assert_eq!(record.session_id, "session-1");
    assert_eq!(record.model, "gemini-4-neon");
    assert_eq!(record.timestamp, at(STEP_SECONDS));
    assert_eq!(record.input_tokens, 100);
    assert_eq!(record.output_tokens, 40);
    assert_eq!(record.cache_read_tokens, 500);
    assert_eq!(
        record.project_path.as_deref(),
        Some(r"C:\Users\dev\my repo")
    );
}

#[test]
fn time_falls_back_to_the_trajectory_and_then_to_the_file() {
    let mut rows = one_request();
    rows.steps.clear();
    assert_eq!(parse(&rows)[0].timestamp, at(TRAJECTORY_SECONDS));

    rows.trajectory = None;
    let record = &parse(&rows)[0];
    assert_eq!(record.timestamp, file_time());
    assert_eq!(record.project_path, None);
}

#[test]
fn output_includes_thinking_and_empty_usage_is_ignored() {
    // Field 3 is the total output. Older rows have only 9 (thinking) and 10 (answer).
    let mut split_output = number_field(2, 10);
    split_output.extend(number_field(9, 30));
    split_output.extend(number_field(10, 12));
    split_output.extend(text_field(11, "split"));
    let step = |usage| {
        step_blob(&StepFixture {
            seconds: STEP_SECONDS,
            usage,
        })
    };
    let rows = ConversationRows {
        steps: vec![
            row(0, step(split_output)),
            row(1, step(text_field(11, "nothing used"))),
        ],
        ..Default::default()
    };
    let records = parse(&rows);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].output_tokens, 42);
}

#[test]
fn a_model_without_a_name_uses_its_number() {
    let model_of = |model_id, model_name| {
        let rows = ConversationRows {
            generations: vec![row(
                0,
                generation_blob(&GenerationFixture {
                    model_id,
                    model_name,
                    usage: usage_blob(model_id, 1, 1, 0, "r"),
                    retries: Vec::new(),
                }),
            )],
            ..Default::default()
        };
        parse(&rows)[0].model.clone()
    };
    assert_eq!(model_of(1532, ""), "gemini-4-neon");
    assert_eq!(model_of(987_654, ""), "antigravity-model-987654");
    assert_eq!(model_of(0, ""), "antigravity-unknown");
    assert_eq!(
        model_of(1318, "Gemini 3.8 Flash (High)"),
        "gemini-3.8-flash-high"
    );
    assert_eq!(model_of(1026, "claude-4.6-opus"), "claude-opus-4-6");
}

#[test]
fn a_step_without_a_model_takes_it_from_the_generation_with_its_index() {
    let rows = ConversationRows {
        generations: vec![row(
            7,
            generation_blob(&GenerationFixture {
                model_id: 1525,
                model_name: "gemini-4-hydrogen",
                usage: Vec::new(),
                retries: Vec::new(),
            }),
        )],
        steps: vec![row(
            7,
            step_blob(&StepFixture {
                seconds: STEP_SECONDS,
                usage: usage_blob(0, 5, 5, 0, "lonely"),
            }),
        )],
        trajectory: None,
    };
    assert_eq!(parse(&rows)[0].model, "gemini-4-hydrogen");
}

#[test]
fn requests_without_an_id_are_all_kept() {
    let step = |index| {
        row(
            index,
            step_blob(&StepFixture {
                seconds: STEP_SECONDS,
                usage: usage_blob(1532, 5, 5, 0, ""),
            }),
        )
    };
    let rows = ConversationRows {
        steps: vec![step(0), step(1)],
        ..Default::default()
    };
    let records = parse(&rows);
    assert_eq!(records.len(), 2);
    assert_ne!(records[0].response_id, records[1].response_id);
}

#[test]
fn a_damaged_row_fails_the_conversation() {
    let mut rows = one_request();
    rows.generations[0].data.truncate(5);
    assert!(parse_gemini_conversation(&rows, "s", file_time()).is_err());

    let no_metadata = ConversationRows {
        generations: vec![row(0, number_field(2, 1))],
        ..Default::default()
    };
    assert!(parse_gemini_conversation(&no_metadata, "s", file_time()).is_err());
}

#[test]
fn a_backup_copy_of_a_conversation_counts_once() {
    let mut records = parse(&one_request());
    let mut backup = records[0].clone();
    backup.session_id = "backup".into();
    backup.model = "antigravity-unknown".into();
    backup.output_tokens = 41;
    records.insert(0, backup);

    let merged = merge_gemini_records(records);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].model, "gemini-4-neon", "a real name wins");
    assert_eq!(merged[0].output_tokens, 41, "the larger count wins");
}

#[test]
fn file_uris_become_windows_paths() {
    let cases = [
        ("file:///C:/Users/dev/app", Some(r"C:\Users\dev\app")),
        ("file:///c%3A/Users/dev/a%20b", Some(r"C:\Users\dev\a b")),
        ("file:///C:/caf%C3%A9/100%", Some(r"C:\café\100%")),
        ("file://server/share/app", Some(r"\\server\share\app")),
        ("file:///home/dev/app", Some("/home/dev/app")),
        ("vscode-remote://wsl/home", None),
        ("", None),
    ];
    for (uri, expected) in cases {
        assert_eq!(file_uri_to_path(uri).as_deref(), expected, "{uri}");
    }
}

// ----- prices -----

#[test]
fn effort_and_routing_names_share_the_price_of_their_model() {
    let cases = [
        ("gemini-3.8-flash-n", "gemini-3.8-flash"),
        ("gemini-3.7-flash-extra-low", "gemini-3.7-flash"),
        ("gemini-4-hydrogen-tiered-high", "gemini-4-hydrogen"),
        ("gemini-4-neon", "gemini-4-neon"),
        ("gemini-pro-orchestrator", "gemini-4-carbon"),
        ("gemini-pro-orchestrator-neon", "gemini-4-neon"),
        ("gemini-pro-orchestrator-argon", "gemini-4-argon"),
        ("gemini-3-flash", "gemini-3-flash-preview"),
        ("gemini-3-flash-agent", "gemini-3.5-flash"),
        ("gemini-3-flash-b", "gemini-3.5-flash"),
        ("claude-opus-5-5-high", "claude-opus-5-5"),
    ];
    for (name, expected) in cases {
        assert_eq!(antigravity_rate_model(name), expected, "{name}");
    }
}

#[test]
fn gemini_prices_follow_the_date_of_the_request() {
    let last_day_of_offer = Utc.with_ymd_and_hms(2026, 12, 31, 23, 0, 0).unwrap();
    let new_year = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
    let paid_cache_writes = Utc.with_ymd_and_hms(2027, 1, 12, 0, 0, 0).unwrap();
    let mut record = parse(&one_request()).remove(0);
    record.input_tokens = 1_000_000;
    record.cache_write_tokens = 1_000_000;
    let mut cost_at = |model: &str, time| {
        record.model = model.into();
        record.timestamp = time;
        price_usage(&record).unwrap()
    };

    assert!((cost_at("gemini-3.8-flash", last_day_of_offer).input - 0.75).abs() < 1e-9);
    assert!((cost_at("gemini-3.8-flash", new_year).input - 1.5).abs() < 1e-9);
    assert!((cost_at("gemini-4-neon", new_year).cache_write - 3.0).abs() < 1e-9);
    assert!((cost_at("gemini-4-neon", paid_cache_writes).cache_write - 3.75).abs() < 1e-9);
}

#[test]
fn gemini_usage_is_priced_and_unknown_models_are_not() {
    let mut record = parse(&one_request()).remove(0);
    record.model = "gemini-3.8-flash-n".into();
    record.timestamp = file_time();
    record.input_tokens = 1_000_000;
    record.output_tokens = 1_000_000;
    record.cache_read_tokens = 1_000_000;
    let cost = price_usage(&record).expect("known model");
    assert!((cost.input - 0.75).abs() < 1e-9);
    assert!((cost.output - 3.75).abs() < 1e-9);
    assert!((cost.cache_read - 0.075).abs() < 1e-9);

    for priced in [
        "gemini-4-neon",
        "gemini-4-hydrogen-tiered-high",
        "claude-opus-5-5-high",
    ] {
        record.model = priced.into();
        assert!(price_usage(&record).is_some(), "{priced}");
    }
    record.model = "antigravity-unknown".into();
    assert!(price_usage(&record).is_none());

    // Gemini 2.5 Pro costs more for a prompt above 200k tokens.
    record.model = "gemini-2.5-pro".into();
    record.cache_read_tokens = 0;
    assert!((price_usage(&record).unwrap().input - 2.5).abs() < 1e-9);
    record.input_tokens = 100_000;
    assert!((price_usage(&record).unwrap().input - 0.125).abs() < 1e-9);
}
