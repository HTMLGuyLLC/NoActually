//! The store's behavior suite: ingest, sync, consent, retention and stats, end to end.

use super::*;
use crate::paths::resolve_db_path;
use crate::rebuild::REBUILDING_KEY;
use crate::retention::REDACTION_KEY;
use engine::{Answer, PromptTier, Signal, Signals};
use jiff::{civil::Date, SignedDuration, Timestamp, ToSpan};
use sources::testing::{cc_ai, cc_correction, cc_user, set_mtime_ago};
use sources::time::rfc3339;
use sources::{FileScan, Source, SourceTurn};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration as StdDuration;

fn turn(human: &str, next: &str, model: &str, ts: &str, key: &str) -> SourceTurn {
    SourceTurn {
        source: "test",
        session: "s1".into(),
        ts: ts.parse().unwrap(),
        key: Some(key.into()),
        turn: engine::Turn {
            human: human.into(),
            prev_ai: Some(engine::AiMsg { text: "Here you go.".into(), model: Some(model.into()) }),
            next_ai: Some(engine::AiMsg { text: next.into(), model: Some(model.into()) }),
            later_ai: Vec::new(),
            chat_model: None,
        },
    }
}

fn scan(turns: Vec<SourceTurn>) -> FileScan {
    FileScan { turns, checkpoint: 100, ..FileScan::default() }
}

fn test_source() -> SourceState {
    SourceState { allowed: true, ..SourceState::new("test") }
}

/// Ingests `turns` as file `path` of the "test" source with no consent limits.
fn ingest(s: &mut Store, path: &str, turns: Vec<SourceTurn>) {
    s.ingest(&test_source(), path, &scan(turns), None, Pass::new(FileMeta { size: 100, mtime: 1 }, false)).unwrap();
}

fn today() -> Date {
    sources::time::today()
}

fn now_ts(days_ago: i64) -> String {
    rfc3339(Timestamp::now() - SignedDuration::from_hours(24 * days_ago))
}

fn stats(s: &Store) -> Stats {
    s.stats(&Filter::default(), today()).unwrap()
}

/// A chat that has gone quiet, so its last message is final.
const SETTLED: StdDuration = StdDuration::from_secs(20 * 60);

fn claude_code(dir: &tempfile::TempDir) -> Vec<Box<dyn Source>> {
    vec![sources::claude_code_at(dir.path().to_path_buf())]
}

/// Appends to a history file and moves its mtime, as a tool writing to it would.
fn write_settled(path: &Path, text: impl AsRef<[u8]>) {
    std::fs::write(path, text).unwrap();
    set_mtime_ago(path, SETTLED);
}

fn append(path: &Path, text: &str) {
    let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(text.as_bytes()).unwrap();
    drop(f);
    set_mtime_ago(path, SETTLED);
}

#[test]
fn counts_messages_corrections_and_models() {
    let mut s = Store::open_in_memory().unwrap();
    let t = now_ts(0);
    ingest(
        &mut s,
        "f",
        vec![
            turn("that's not a real page", "You're right, it doesn't exist.", "claude-opus-5-5", &t, "a"),
            turn("thanks", "Anytime.", "claude-opus-5-5", &t, "b"),
            turn("still not working", "Checking the logs.", "gpt-5.1", &t, "c"),
        ],
    );
    let all = stats(&s);
    assert_eq!((all.messages, all.corrections, all.corrections_last_7d), (3, 2, 2));
    assert_eq!(all.categories.get("made_it_up"), Some(&1));
    assert_eq!(
        (all.overall.tier, all.overall.verdict, all.overall.corrections),
        (None, Answer::Hmm, 2),
        "too few tasks to score"
    );

    let opus = s
        .stats(
            &Filter { family: Some("Claude Opus".into()), version: Some("5.5".into()), ..Default::default() },
            today(),
        )
        .unwrap();
    assert_eq!((opus.messages, opus.corrections), (2, 1));
    let family = s.stats(&Filter { family: Some("Claude Opus".into()), ..Default::default() }, today()).unwrap();
    assert_eq!(family.messages, 2);
    let none = s.stats(&Filter { version: Some("9.9".into()), ..Default::default() }, today()).unwrap();
    assert_eq!((none.messages, none.first_day), (0, None));
    let openai = s.stats(&Filter { provider: Some("OpenAI".into()), ..Default::default() }, today()).unwrap();
    assert_eq!((openai.messages, openai.corrections), (1, 1));
}

#[test]
fn stats_json_matches_the_ui_contract() {
    let mut s = Store::open_in_memory().unwrap();
    let t = now_ts(0);
    let corrections: Vec<_> =
        (0..7).map(|i| turn("that's not a real page", "You're right.", "m", &t, &i.to_string())).collect();
    ingest(&mut s, "f", corrections);
    let v = serde_json::to_value(stats(&s)).unwrap();
    let o = &v["overall"];
    assert_eq!((o["tier"].is_null(), o["score"].is_null(), &o["verdict"]), (true, true, &serde_json::json!("hmm")));
    assert_eq!((o["corrections"].as_i64(), &o["to_rank"]), (Some(7), &v["prompts"]["to_rank"]));
    let per_model = |k: &str| v["models"].as_array().unwrap().iter().map(|m| m[k].as_i64().unwrap()).sum::<i64>();
    assert_eq!(
        (per_model("tasks"), per_model("continued")),
        (v["prompts"]["tasks"].as_i64().unwrap(), v["prompts"]["continued"].as_i64().unwrap()),
        "every task is under some model"
    );
    let entry = &v["hall_of_fame"][0];
    assert_eq!(entry["category"], "made_it_up");
    assert_eq!(entry["source_name"], "test", "unknown sources fall back to their id");
}

#[test]
fn hall_names_known_sources() {
    let mut s = Store::open_in_memory().unwrap();
    let state = SourceState { allowed: true, ..SourceState::new("claude-code") };
    let t = turn("no, that's wrong", "You're right.", "m", &now_ts(0), "k");
    s.ingest(&state, "f", &scan(vec![t]), None, Pass::new(FileMeta::default(), false)).unwrap();
    assert_eq!(stats(&s).hall_of_fame[0].source_name, "Claude Code");
}

#[test]
fn weekly_buckets_split_on_monday() {
    let mut s = Store::open_in_memory().unwrap();
    // Local noon is the same day in every timezone; a fixed UTC hour isn't.
    let noon = |day: i8| {
        rfc3339(
            jiff::civil::date(2026, 10, day)
                .at(12, 0, 0, 0)
                .to_zoned_datetime(sources::time::local_zone())
                .unwrap()
                .timestamp(),
        )
    };
    let (sunday, monday) = (noon(25), noon(26));
    ingest(
        &mut s,
        "f",
        vec![turn("no, that's wrong", "You're right.", "m", &sunday, "a"), turn("thanks", "Sure.", "m", &monday, "b")],
    );
    let w = s.stats(&Filter::default(), "2026-10-27".parse().unwrap()).unwrap().weekly;
    let d = |s: &str| s.parse::<Date>().unwrap();
    let row = |w: &WeekRow| (w.week, w.messages, w.corrections);
    assert_eq!(w.iter().map(row).collect::<Vec<_>>(), vec![(d("2026-10-19"), 1, 1), (d("2026-10-26"), 1, 0)]);
    // The week's breakdown: which kind of correction it was, and steering on that week's tasks.
    assert_eq!(w[0].categories, [("just_wrong".to_string(), 1)].into());
    assert!(w[1].categories.is_empty());
    assert!(w.iter().all(|w| w.steering.values().all(|n| *n == 0)), "first messages have no steering");
}

#[test]
fn streaks_count_days_you_used_ai_and_peak_hour_comes_from_corrections() {
    let mut s = Store::open_in_memory().unwrap();
    let at = |days_ago: i64| rfc3339(Timestamp::now() - SignedDuration::from_hours(24 * days_ago));
    let corrections = [0, 2, 5].map(|d| turn("no, that's wrong", "You're right.", "m", &at(d), &d.to_string()));
    ingest(&mut s, "f", corrections.into());
    // A day with nothing to correct is a good day: it keeps the streak instead of breaking it.
    ingest(&mut s, "g", vec![turn("thanks, looks great", "Glad it helped.", "m", &at(1), "clean")]);
    let st = stats(&s);
    assert_eq!((st.current_streak_days, st.best_streak_days), (3, 3));
    assert!(st.peak_hour.is_some());
    assert_eq!(Store::open_in_memory().unwrap().stats(&Filter::default(), today()).unwrap().peak_hour, None);
}

#[test]
fn copies_are_never_counted_twice() {
    let mut s = Store::open_in_memory().unwrap();
    let t = now_ts(0);
    let one = || vec![turn("no, that's wrong", "You're right.", "claude-opus-5-5", &t, "same-id")];
    ingest(&mut s, "f1", one());
    ingest(&mut s, "f2", one());
    assert_eq!(stats(&s).corrections, 1);
}

#[test]
fn backfill_window_is_respected() {
    let mut s = Store::open_in_memory().unwrap();
    let state = SourceState { backfill_since: Some(today() - 7.days()), ..test_source() };
    let old = turn("no, that's wrong", "You're right.", "m", &now_ts(40), "x");
    s.ingest(&state, "f", &scan(vec![old.clone()]), None, Pass::new(FileMeta::default(), false)).unwrap();
    assert_eq!(stats(&s).messages, 0);

    // Skipped messages aren't marked as seen, so allowing all history later still counts them.
    s.ingest(&test_source(), "f", &scan(vec![old]), None, Pass::new(FileMeta::default(), false)).unwrap();
    assert_eq!(stats(&s).messages, 1);
}

#[test]
fn retention_steps_down_and_pins_hold() {
    let mut s = Store::open_in_memory().unwrap();
    s.set_retention(Retention { level: Level::Full, full_days: 30, snippet_days: 365 }).unwrap();
    ingest(
        &mut s,
        "f",
        vec![
            turn("no, that's wrong. Email me at pat@example.com", "You're right, my mistake.", "m", &now_ts(1), "new"),
            turn("that's not a real page", "You're right.", "m", &now_ts(60), "mid"),
            turn("you missed the tests", "My mistake.", "m", &now_ts(400), "old"),
            turn("you forgot the docs", "My mistake.", "m", &now_ts(400), "pinned"),
        ],
    );
    let pinned_id: i64 =
        s.conn.query_row("SELECT id FROM events WHERE human_full LIKE '%docs%'", [], |r| r.get(0)).unwrap();
    s.pin(pinned_id, true).unwrap();
    s.sweep(Timestamp::now()).unwrap();

    let level = |needle: &str| -> (String, Option<String>, Option<String>) {
        s.conn
            .query_row(
                "SELECT level, human_full, human_snip FROM events WHERE seen_key = ?1",
                [hash(&["test", needle])],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    let (l, full, _) = level("new");
    assert_eq!(l, "full");
    assert!(full.unwrap().contains("[email]"), "full text is still redacted");
    assert_eq!(level("mid").0, "snippet");
    assert_eq!(level("old"), ("category".into(), None, None));
    assert_eq!(level("pinned").0, "full");

    // Lowering the level applies to what's already stored, right away.
    s.set_retention(Retention { level: Level::Category, full_days: 30, snippet_days: 365 }).unwrap();
    assert_eq!(level("new"), ("category".into(), None, None));
    assert_eq!(level("pinned").0, "full", "pins still hold");
    s.pin(pinned_id, false).unwrap();
    s.sweep(Timestamp::now()).unwrap();
    assert_eq!(level("pinned"), ("category".into(), None, None), "unpinned text steps down on the next sweep");
    assert!(stats(&s).hall_of_fame.is_empty(), "no text left to show");
}

#[test]
fn category_level_keeps_no_text_from_the_start() {
    let mut s = Store::open_in_memory().unwrap();
    s.set_retention(Retention { level: Level::Category, ..Retention::default() }).unwrap();
    ingest(&mut s, "f", vec![turn("no, that's wrong", "You're right.", "m", &now_ts(0), "k")]);
    let text: (Option<String>, Option<String>) =
        s.conn.query_row("SELECT human_full, human_snip FROM events", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(text, (None, None));
    assert_eq!(stats(&s).corrections, 1, "still counted");
}

#[test]
fn retention_is_validated() {
    let s = Store::open_in_memory().unwrap();
    let bad = Retention { full_days: 0, ..Retention::default() };
    assert_eq!(bad.validate().unwrap_err().to_string(), "Keep text for at least 1 day.");
    assert!(s.set_retention(bad).is_err());
    assert_eq!(s.retention().unwrap(), Retention::default(), "nothing saved");
    let huge = Retention { snippet_days: u32::MAX, ..Retention::default() };
    assert!(huge.validate().is_err() && s.set_retention(huge).is_err(), "absurd periods are refused");
    assert!(Retention { full_days: 36_500, snippet_days: 36_500, ..Retention::default() }.validate().is_ok());
    // A bad value already on disk skips the sweep instead of panicking.
    s.set_setting("retention", r#"{"level":"snippet","full_days":30,"snippet_days":4000000000}"#).unwrap();
    assert_eq!(s.sweep(Timestamp::now()).unwrap(), 0);
    assert_eq!("snippet".parse::<Level>().unwrap(), Level::Snippet);
    assert!("everything".parse::<Level>().is_err());
}

#[test]
fn keeping_less_is_a_lower_level_or_fewer_days() {
    let saved = Retention { level: Level::Full, ..Retention::default() };
    let less = |r: Retention| r.keeps_less_than(&saved);
    assert!(!less(saved), "the same settings");
    assert!(!less(Retention { level: Level::Full, full_days: 60, snippet_days: 400 }));
    assert!(less(Retention { level: Level::Category, ..saved }));
    assert!(less(Retention { full_days: 29, ..saved }));
    assert!(less(Retention { snippet_days: 364, ..saved }));
    assert!(less(Retention { level: Level::Full, full_days: 7, ..saved }), "more of one, less of another");
    let snippet = Retention { level: Level::Snippet, full_days: 30, ..saved };
    assert!(
        !Retention { level: Level::Full, full_days: 7, ..snippet }.keeps_less_than(&snippet),
        "full days weren't in use"
    );
    let none = Retention { level: Level::Category, snippet_days: 365, ..saved };
    assert!(!Retention { level: Level::Category, snippet_days: 7, ..none }.keeps_less_than(&none), "no days in use");
}

#[test]
fn forget_deletes_everything_for_a_source() {
    let mut s = Store::open_in_memory().unwrap();
    s.allow("test", None).unwrap();
    ingest(&mut s, "f", vec![turn("no, that's wrong", "You're right.", "m", &now_ts(0), "k")]);
    s.forget("test").unwrap();
    let left: i64 = s
        .conn
        .query_row("SELECT (SELECT COUNT(*) FROM events)+(SELECT COUNT(*) FROM daily)+(SELECT COUNT(*) FROM seen)+(SELECT COUNT(*) FROM files)+(SELECT COUNT(*) FROM sources)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn consent_paths_and_pause_are_stored() {
    let s = Store::open_in_memory().unwrap();
    s.add_path("chatgpt-export", "/exports/a.json").unwrap();
    s.add_path("chatgpt-export", "/exports/a.json").unwrap();
    s.add_path("chatgpt-export", "/exports/b.json").unwrap();
    let st = s.source_state("chatgpt-export").unwrap().unwrap();
    assert_eq!(st.paths, ["/exports/a.json", "/exports/b.json"], "no duplicates, order kept");
    assert!(!st.allowed, "adding a path alone is not consent");

    s.import("claude-ai-export", "/exports/c.json").unwrap();
    let st = s.source_state("claude-ai-export").unwrap().unwrap();
    assert!(st.allowed && st.paths == ["/exports/c.json"], "importing allows it");

    s.set_paused("claude-ai-export", true).unwrap();
    assert!(s.source_state("claude-ai-export").unwrap().unwrap().paused);
    s.allow("claude-ai-export", None).unwrap();
    let st = s.source_state("claude-ai-export").unwrap().unwrap();
    assert!(!st.paused && st.paths == ["/exports/c.json"], "allowing again unpauses and keeps paths");
}

#[test]
fn imports_are_read_from_their_paths() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("conversations.json");
    let convs = serde_json::json!([{"uuid":"c","chat_messages":[
        {"uuid":"1","sender":"assistant","text":"Use /admin","created_at":now_ts(1)},
        {"uuid":"2","sender":"human","text":"that page doesn't exist","created_at":now_ts(1)},
        {"uuid":"3","sender":"assistant","text":"You're right.","created_at":now_ts(1)}
    ]}]);
    std::fs::write(&p, convs.to_string()).unwrap();
    let mut s = Store::open_in_memory().unwrap();
    s.import("claude-ai-export", &p.to_string_lossy()).unwrap();
    let r = sync(&mut s, &sources::all()).unwrap();
    assert_eq!((r.files_read, r.corrections), (1, 1));
    assert_eq!(sync(&mut s, &sources::all()).unwrap().files_read, 0, "unchanged exports aren't re-read");
}

#[test]
fn nothing_is_read_without_consent_and_live_appends_count_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc.jsonl");
    let ts = rfc3339(Timestamp::now());
    std::fs::write(&path, cc_ai("claude-opus-5-5", &ts, "Use /admin.") + &cc_user("u1", &ts, "that's not a real page"))
        .unwrap();

    let mut s = Store::open_in_memory().unwrap();
    let all = claude_code(&dir);
    // Not allowed yet: nothing read.
    assert_eq!(sync(&mut s, &all).unwrap().files_read, 0);

    s.allow("claude-code", None).unwrap();
    let r = sync(&mut s, &all).unwrap();
    assert_eq!((r.files_read, r.messages), (1, 0), "the message waits for its reply");

    append(&path, &cc_ai("claude-opus-5-5", &ts, "You're right, my mistake."));
    let r = sync(&mut s, &all).unwrap();
    assert_eq!((r.messages, r.corrections), (1, 1));
    let again = sync(&mut s, &all).unwrap();
    assert_eq!((again.files_read, again.messages), (0, 0));
    assert_eq!(stats(&s).corrections, 1);
}

#[test]
fn quiet_files_count_their_last_unanswered_message() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc.jsonl");
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    std::fs::write(&path, cc_ai("claude-opus-5-5", &ts, "Done.") + &cc_user("u1", &ts, "you missed the tests"))
        .unwrap();
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    let all = claude_code(&dir);
    assert_eq!(sync(&mut s, &all).unwrap().messages, 0, "still being written");
    set_mtime_ago(&path, StdDuration::from_secs(20 * 60));
    let r = sync(&mut s, &all).unwrap();
    assert_eq!((r.messages, r.corrections), (1, 1), "a quiet file is final");
    assert_eq!(sync(&mut s, &all).unwrap().files_read, 0);
}

#[test]
fn rewritten_or_shrunk_files_never_double_count() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc.jsonl");
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(2));
    let body = cc_ai("claude-opus-5-5", &ts, "Use /admin.")
        + &cc_user("u1", &ts, "that's not a real page")
        + &cc_ai("claude-opus-5-5", &ts, "You're right.");
    write_settled(&path, &body);
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();

    // The tool rewrites the file (compaction, re-save): it's re-read from zero, keys block copies.
    std::fs::write(&path, format!("{{\"type\":\"summary\"}}\n{body}")).unwrap();
    set_mtime_ago(&path, SETTLED);
    assert_eq!(sync(&mut s, &all).unwrap().files_read, 1);
    std::fs::write(&path, &body[..body.len() / 2]).unwrap(); // shrinks
    set_mtime_ago(&path, SETTLED);
    assert_eq!(sync(&mut s, &all).unwrap().files_read, 1);

    let st = stats(&s);
    assert_eq!((st.messages, st.corrections), (1, 1));
}

#[test]
fn unreadable_files_are_reported_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now());
    write_settled(&dir.path().join("a.jsonl"), cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u", &ts));
    let mut s = Store::open_in_memory().unwrap();
    s.import("chatgpt-export", &dir.path().join("conversations.json").to_string_lossy()).unwrap();
    std::fs::write(dir.path().join("conversations.json"), "{not json").unwrap();
    s.allow("claude-code", None).unwrap();
    let mut all = sources::all();
    all[0] = sources::claude_code_at(dir.path().to_path_buf());
    let r = sync(&mut s, &all).unwrap();
    assert_eq!(r.corrections, 1, "the good file still counts");
    assert_eq!(r.errors.len(), 1);
    assert!(r.errors[0].contains("conversations.json"), "{:?}", r.errors);
}

#[test]
fn paused_and_revoked_sources_are_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now());
    write_settled(&dir.path().join("a.jsonl"), cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u", &ts));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    s.set_paused("claude-code", true).unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().files_read, 0);
    s.set_paused("claude-code", false).unwrap();
    s.revoke("claude-code").unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().files_read, 0);
    s.allow("claude-code", None).unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().corrections, 1);
}

#[test]
fn rule_changes_rebuild_scores_but_keep_consent() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    let body = cc_ai("claude-opus-5-5", &ts, "hi") + &cc_ai("<synthetic>", &ts, "API Error");
    write_settled(&dir.path().join("a.jsonl"), body + &cc_correction("u", &ts));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    assert!(!sync(&mut s, &all).unwrap().rescored, "a fresh store has nothing to rebuild");

    // Pretend these scores came from older rules.
    s.set_setting("rules_version", "1").unwrap();
    let r = sync(&mut s, &all).unwrap();
    assert!(r.rescored);
    assert_eq!(r.corrections, 1, "history was re-read");
    assert!(s.source_state("claude-code").unwrap().unwrap().allowed, "consent survives");
    let st = stats(&s);
    assert_eq!(st.corrections, 1);
    assert_eq!(
        (st.models[0].family.as_str(), st.models[0].version.as_str()),
        ("Claude Opus", "5.5"),
        "never the placeholder"
    );
    assert!(!sync(&mut s, &all).unwrap().rescored, "only once");
}

#[test]
fn from_now_on_skips_existing_history_but_counts_new_messages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.jsonl");
    // Written earlier today: must not count when the person picks "From now on".
    std::fs::write(&path, cc_correction("old", &rfc3339(Timestamp::now() - SignedDuration::from_mins(30)))).unwrap();
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    assert_eq!(s.start_from_now(all[0].as_ref()).unwrap(), 1);
    assert_eq!(sync(&mut s, &all).unwrap().messages, 0);

    append(&path, &cc_correction("new", &rfc3339(Timestamp::now())));
    let r = sync(&mut s, &all).unwrap();
    assert_eq!((r.messages, r.corrections), (1, 1), "only the new message counts");
}

#[test]
fn allowing_more_history_re_reads_old_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.jsonl");
    write_settled(&path, cc_correction("old", &rfc3339(Timestamp::now() - SignedDuration::from_hours(3))));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    s.start_from_now(all[0].as_ref()).unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().messages, 0);

    // "All history" reaches back past the EOF checkpoint, so the old message is found.
    s.allow("claude-code", None).unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().messages, 1);

    // Allowing the same window again keeps checkpoints: nothing is re-read.
    s.allow("claude-code", None).unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().files_read, 0);
}

#[test]
fn history_from_the_from_now_on_day_re_reads_that_day() {
    // "From now on" skipped the part of today before it, so "since today" reaches back.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.jsonl");
    let midnight = today().to_zoned_datetime(sources::time::local_zone()).unwrap().timestamp();
    let earlier_today = (Timestamp::now() - SignedDuration::from_mins(1)).max(midnight);
    write_settled(&path, cc_correction("old", &rfc3339(earlier_today)));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    s.start_from_now(all[0].as_ref()).unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().messages, 0);

    s.allow("claude-code", Some(today())).unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().messages, 1);
}

#[test]
fn from_now_on_survives_a_rules_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.jsonl");
    write_settled(&path, cc_correction("old", &rfc3339(Timestamp::now() - SignedDuration::from_hours(3))));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    s.start_from_now(all[0].as_ref()).unwrap();
    append(&path, &cc_correction("new", &rfc3339(Timestamp::now())));
    sync(&mut s, &all).unwrap();
    assert_eq!(stats(&s).messages, 1);

    // A later release changes the rules: scores rebuild from disk, and the old message stays out.
    s.set_setting("rules_version", "1").unwrap();
    assert!(sync(&mut s, &all).unwrap().rescored);
    assert_eq!(stats(&s).messages, 1, "still only the message after the cutoff");

    // Choosing "All history" later clears the cutoff.
    s.allow("claude-code", None).unwrap();
    assert!(s.source_state("claude-code").unwrap().unwrap().start_after.is_none());
}

#[test]
fn db_path_prefers_the_new_variable() {
    let env = |vars: &'static [(&'static str, &'static str)]| {
        move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(v))
    };
    // Absolute on every OS (on Windows "/data" has no drive letter, so it isn't).
    let dir = std::env::temp_dir();
    let data = Some(dir.clone());
    assert_eq!(resolve_db_path(env(&[]), data.clone()).unwrap(), dir.join("app.noactually").join("noactually.db"));
    assert_eq!(resolve_db_path(env(&[("WA_DB", "/old.db")]), data.clone()).unwrap(), PathBuf::from("/old.db"));
    let both = env(&[("WA_DB", "/old.db"), ("NOACTUALLY_DB", "/new.db")]);
    assert_eq!(resolve_db_path(both, data.clone()).unwrap(), PathBuf::from("/new.db"));
    let empty_new = env(&[("WA_DB", "/old.db"), ("NOACTUALLY_DB", "")]);
    assert_eq!(resolve_db_path(empty_new, data).unwrap(), PathBuf::from("/old.db"), "empty means unset");
    assert!(matches!(resolve_db_path(env(&[]), None), Err(Error::NoDataDir)));
    assert!(matches!(resolve_db_path(env(&[]), Some("relative".into())), Err(Error::NoDataDir)), "never relative");
}

/// (daily rows, events, sessions, seen keys): everything a rebuild must not lose.
fn kept_counts(s: &Store) -> (i64, i64, i64, i64) {
    s.conn
        .query_row(
            "SELECT (SELECT count(*) FROM daily), (SELECT count(*) FROM events),
                    (SELECT count(*) FROM sessions), (SELECT count(*) FROM seen)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
}

#[test]
fn a_rebuild_keeps_what_it_cant_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    let file = dir.path().join("a.jsonl");
    write_settled(&file, cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();
    let before = kept_counts(&s);
    assert!(before.0 > 0 && before.1 == 1, "a day and a correction to lose");

    s.revoke("claude-code").unwrap();
    s.set_setting("rules_version", "1").unwrap();
    assert!(sync(&mut s, &all).unwrap().rescored);
    assert_eq!(kept_counts(&s), before, "stop reading keeps your scores, through a rebuild too");

    s.allow("claude-code", None).unwrap();
    std::fs::remove_file(&file).unwrap();
    s.set_setting("rules_version", "1").unwrap();
    assert!(sync(&mut s, &all).unwrap().rescored);
    assert_eq!(kept_counts(&s), before, "a history file that's gone keeps its chat");

    write_settled(&file, cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts));
    sync(&mut s, &all).unwrap();
    assert_eq!(kept_counts(&s), before, "and it can't count twice if the file comes back");

    let kept: i64 = s.conn.query_row("SELECT count(*) FROM kept_daily", [], |r| r.get(0)).unwrap();
    assert_eq!(kept, 0, "nothing stays set aside once the rebuild is done");
    assert_eq!(s.get_setting(REBUILDING_KEY).unwrap(), None);
}

#[test]
fn a_rebuild_drops_a_chat_that_no_longer_has_any_of_your_messages() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    let file = dir.path().join("a.jsonl");
    write_settled(&file, cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();
    assert_eq!(kept_counts(&s).1, 1);

    // Newer rules see the same chat's only message as another agent's, not the person's.
    let agent = "Another Claude session sent a message:\nNo, that's wrong.";
    write_settled(
        &file,
        cc_ai("claude-opus-5-5", &ts, "hi") + &cc_user("u1", &ts, agent) + &cc_ai("claude-opus-5-5", &ts, "ok"),
    );
    s.set_setting("rules_version", "1").unwrap();
    assert!(sync(&mut s, &all).unwrap().rescored);
    assert_eq!(kept_counts(&s), (0, 0, 0, 0), "the chat was read again, so what older rules counted goes");
}

#[test]
fn a_day_with_some_of_its_chats_gone_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    let chat = |n: &str| cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction(n, &ts);
    let (stays, goes) = (dir.path().join("stays.jsonl"), dir.path().join("goes.jsonl"));
    write_settled(&stays, chat("u1"));
    write_settled(&goes, chat("u2"));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();
    let totals = |s: &Store| -> Vec<(String, i64)> {
        let mut q = s.conn.prepare("SELECT kind, sum(n) FROM daily GROUP BY kind ORDER BY kind").unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    };
    let (before, counts) = (kept_counts(&s), totals(&s));
    assert_eq!(before.1, 2, "a correction in each chat");

    std::fs::remove_file(&goes).unwrap();
    s.set_setting("rules_version", "1").unwrap();
    let r = sync(&mut s, &all).unwrap();
    assert_eq!((r.rescored, r.files_read), (true, 1), "only one chat is left to read");
    assert_eq!(kept_counts(&s), before, "the chat whose file is gone comes back, on a day that was read too");
    assert_eq!(totals(&s), counts, "and so do its share of the day's counts");

    s.set_setting("rules_version", "1").unwrap();
    sync(&mut s, &all).unwrap();
    assert_eq!(totals(&s), counts, "a second rebuild doesn't count them twice");
}

#[test]
fn a_rebuild_cut_short_loses_nothing_and_forget_reaches_what_it_set_aside() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    write_settled(&dir.path().join("a.jsonl"), cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();
    let before = kept_counts(&s);

    s.reset_scores().unwrap(); // the app quits here
    assert_eq!(kept_counts(&s).0, 0);
    s.reset_scores().unwrap(); // and the next rebuild starts from what was set aside
    s.revoke("claude-code").unwrap();
    sync(&mut s, &all).unwrap();
    assert_eq!(kept_counts(&s), before);

    s.reset_scores().unwrap();
    s.forget("claude-code").unwrap();
    sync(&mut s, &all).unwrap();
    assert_eq!(kept_counts(&s), (0, 0, 0, 0), "forget deletes the rows a rebuild was holding too");
}

#[test]
fn scores_from_newer_rules_are_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    write_settled(&dir.path().join("a.jsonl"), cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();
    let newer = (engine::RULES_VERSION + 1).to_string();
    s.set_setting("rules_version", &newer).unwrap();
    assert!(!sync(&mut s, &all).unwrap().rescored, "an older build can't read them better");
    assert_eq!(s.get_setting("rules_version").unwrap().as_deref(), Some(newer.as_str()));
}

#[test]
fn pins_survive_a_rules_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    let file = dir.path().join("a.jsonl");
    let correction = |n: &str| cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction(n, &ts);
    write_settled(&file, correction("u1") + &correction("u2"));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();
    let pinned_id: i64 = s.conn.query_row("SELECT min(id) FROM events", [], |r| r.get(0)).unwrap();
    s.pin(pinned_id, true).unwrap();
    let pins = |s: &Store| -> (i64, i64) {
        s.conn
            .query_row("SELECT count(*), coalesce(sum(pinned), 0) FROM events", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    };

    s.set_setting("rules_version", "1").unwrap(); // pretend older rules
    assert!(sync(&mut s, &all).unwrap().rescored);
    assert_eq!(pins(&s), (2, 1), "both corrections are back, and the pinned one isn't counted twice");
    let still: i64 = s.conn.query_row("SELECT id FROM events WHERE pinned = 1", [], |r| r.get(0)).unwrap();
    assert_eq!(still, pinned_id, "the pinned correction was kept, not re-created");

    std::fs::remove_file(&file).unwrap(); // the tool cleaned up old history
    s.set_setting("rules_version", "1").unwrap();
    assert!(sync(&mut s, &all).unwrap().rescored);
    assert_eq!(pins(&s), (2, 1), "a deleted history file costs nothing: its day is kept as counted");
    let text: Option<String> =
        s.conn.query_row("SELECT human_snip FROM events WHERE pinned = 1", [], |r| r.get(0)).unwrap();
    assert!(text.is_some(), "and the pin keeps its text");

    s.forget("claude-code").unwrap();
    assert_eq!(pins(&s), (0, 0), "forgetting a source deletes its pinned corrections too");
}

#[test]
fn an_unreadable_retention_setting_keeps_no_text() {
    let mut s = Store::open_in_memory().unwrap();
    assert_eq!(s.retention().unwrap(), Retention::default());
    for bad in ["not json", r#"{"level":"full","full_days":0,"snippet_days":9}"#, r#"{"level":"everything"}"#] {
        s.set_setting("retention", bad).unwrap();
        assert_eq!(s.retention().unwrap().level, Level::Category, "{bad}");
    }
    ingest(&mut s, "f", vec![turn("no, that's wrong", "You're right.", "m", &now_ts(1), "k")]);
    let text: Option<String> = s.conn.query_row("SELECT human_snip FROM events", [], |r| r.get(0)).unwrap();
    assert!(text.is_none(), "new corrections keep no text while the setting is unreadable");
}

#[test]
fn an_unreadable_retention_setting_never_deletes_stored_text() {
    let mut s = Store::open_in_memory().unwrap();
    s.set_retention(Retention { level: Level::Full, ..Retention::default() }).unwrap();
    ingest(&mut s, "f", vec![turn("no, that's wrong", "You're right.", "m", &now_ts(1), "k")]);
    s.set_setting("retention", r#"{"level":"everything"}"#).unwrap(); // e.g. saved by a newer version
    assert_eq!(s.sweep(Timestamp::now()).unwrap(), 0);
    let (level, text): (String, Option<String>) =
        s.conn.query_row("SELECT level, human_full FROM events", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(level, "full");
    assert!(text.is_some(), "text the user chose to keep stays until the setting is readable again");
}

#[test]
fn flush_deleted_truncates_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("t.db")).unwrap();
    s.set_setting("a", "b").unwrap();
    s.flush_deleted().unwrap();
    let wal = std::fs::metadata(dir.path().join("t.db-wal")).map_or(0, |m| m.len());
    assert_eq!(wal, 0);
}

/// A chat's first message (no AI reply before it) in chat `session`.
fn opener(human: &str, session: &str, ts: &str, key: &str) -> SourceTurn {
    let mut t = turn(human, "On it.", "claude-opus-5-5", ts, key);
    t.session = session.into();
    t.turn.prev_ai = None;
    t
}

fn reply(human: &str, session: &str, ts: &str, key: &str) -> SourceTurn {
    SourceTurn { session: session.into(), ..turn(human, "Okay.", "claude-opus-5-5", ts, key) }
}

#[test]
fn prompts_count_tasks_signals_and_steering() {
    let mut s = Store::open_in_memory().unwrap();
    let t = now_ts(0);
    let sharp = "In src/app.ts the button should open settings. Don't touch the router.";
    ingest(
        &mut s,
        "f",
        vec![
            opener("fix it", "a", &t, "1"),
            reply("also, it needs to work offline", "a", &t, "2"),
            reply("thanks", "a", &t, "3"),
            opener(sharp, "b", &t, "4"),
            reply("still not working", "b", &t, "5"),
            reply("great, now add a CSV export", "b", &t, "6"),
            opener("what does this do?", "c", &t, "7"),
            reply("I meant the other file", "c", &t, "8"), // no task in this chat: not counted
        ],
    );
    let b = stats(&s).prompts;
    // The CSV export got no reply yet, so it can't have needed steering: it doesn't count either way.
    assert_eq!((b.tasks, b.continued, b.landed), (3, 2, 1), "only the added requirement counts against you");
    assert_eq!(b.grades, BTreeMap::from([("thin".into(), 2), ("sharp".into(), 1)]));
    assert_eq!(b.signals, BTreeMap::from([("spot".into(), 1), ("done".into(), 1), ("limits".into(), 1)]));
    let steering: BTreeMap<String, i64> =
        [("ai_wrong", 1), ("added", 1), ("clarified", 0), ("redo", 0)].map(|(k, n)| (k.into(), n)).into();
    assert_eq!(b.steering, steering);
    assert_eq!((b.window_tasks, b.tier, b.to_rank), (2, None, 8), "too few tasks to rank");
    let models = stats(&s).models;
    let sum = |f: fn(&ModelRow) -> i64| models.iter().map(f).sum::<i64>();
    assert_eq!(
        (sum(|m| m.tasks), sum(|m| m.continued), sum(|m| m.landed)),
        (3, 2, 1),
        "the picker's per-model prompts"
    );
    let msgs: Vec<i64> = s
        .conn()
        .prepare("SELECT messages FROM tasks ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(msgs, [3, 2, 1], "each chat's replies count toward its latest task");
}

#[test]
fn prompt_tiers_come_from_the_last_28_days_of_tasks_that_continued() {
    let mut s = Store::open_in_memory().unwrap();
    let (now, old) = (now_ts(0), now_ts(40));
    let mut turns = Vec::new();
    for i in 0..12 {
        turns.push(opener("add a CSV export", &format!("n{i}"), &now, &format!("n{i}")));
        turns.push(reply("thanks", &format!("n{i}"), &now, &format!("nr{i}")));
    }
    turns.push(reply("I forgot to mention it should be gzipped", "n0", &now, "x"));
    // One-shot tasks can't need steering, so they don't pad the score.
    for i in 0..3 {
        turns.push(opener("add a CSV export", &format!("q{i}"), &now, &format!("q{i}")));
    }
    // Tasks from before the window don't drag it down.
    for i in 0..5 {
        turns.push(opener("add a CSV export", &format!("o{i}"), &old, &format!("o{i}")));
        turns.push(reply("scrap that", &format!("o{i}"), &old, &format!("ox{i}")));
    }
    ingest(&mut s, "f", turns);
    let b = stats(&s).prompts;
    assert_eq!((b.tasks, b.continued, b.landed), (20, 17, 11));
    assert_eq!((b.window_tasks, b.window_landed), (12, 11));
    assert_eq!((b.tier, b.next_tier, b.to_rank), (Some(PromptTier::Architect), None, 0));
    let tip = b.tip.unwrap();
    assert_eq!((tip.signal.as_str(), tip.pct_of_prompts, tip.landed_with_without), ("spot", 0.0, None));
}

#[test]
fn a_tip_quotes_the_gap_only_when_history_backs_it() {
    let mut s = Store::open_in_memory().unwrap();
    let t = now_ts(0);
    let mut turns = Vec::new();
    // Prompts with a purpose always land; those that don't are steered half the time.
    for i in 0..30 {
        let why = i < 10;
        let human = if why { "add a CSV export because finance needs it" } else { "add a CSV export" };
        turns.push(opener(human, &format!("c{i}"), &t, &format!("c{i}")));
        if !why && i % 2 == 0 {
            turns.push(reply("oh and make it gzipped", &format!("c{i}"), &t, &format!("x{i}")));
        }
    }
    ingest(&mut s, "f", turns);
    let tip = stats(&s).prompts.tip.unwrap();
    // "spot" is carried least (never), so it's the tip; "why" would be the one with a real gap.
    assert_eq!(tip.signal, "spot");
    assert_eq!(tip.landed_with_without, None, "no prompts carried it, so there's nothing to compare");
    let groups =
        [(Signals(Signal::Why.bit()), true, true, 10), (Signals(0), true, true, 10), (Signals(0), true, false, 10)];
    let why_tip = super::stats::tip_for(&groups, Signal::Why);
    assert_eq!(why_tip.landed_with_without, Some((100.0, 50.0)));
    let small = [(Signals(Signal::Why.bit()), true, true, 9), (Signals(0), true, false, 10)];
    assert_eq!(super::stats::tip_for(&small, Signal::Why).landed_with_without, None, "too few to say");
}

#[test]
fn prompts_follow_the_filter_and_are_forgotten_and_rebuilt() {
    let mut s = Store::open_in_memory().unwrap();
    let t = now_ts(0);
    let mut gpt = opener("add a CSV export", "g", &t, "g");
    gpt.turn.next_ai.as_mut().unwrap().model = Some("gpt-5.1".into());
    ingest(&mut s, "f", vec![opener("add a CSV export", "a", &t, "a"), gpt]);
    let only = |provider: &str| Filter { provider: Some(provider.into()), ..Default::default() };
    assert_eq!(s.stats(&only("OpenAI"), today()).unwrap().prompts.tasks, 1);
    assert_eq!(stats(&s).prompts.tasks, 2);
    s.reset_scores().unwrap();
    assert_eq!(stats(&s).prompts.tasks, 0, "a rules rebuild clears tasks with the other scores");
    ingest(&mut s, "f", vec![opener("add a CSV export", "a", &t, "a")]);
    s.forget("test").unwrap();
    let b = stats(&s).prompts;
    assert_eq!((b.tasks, b.to_rank, b.steering.values().sum::<i64>(), b.tip), (0, 10, 0, None));
}

#[test]
fn every_steer_cause_is_a_tasks_column() {
    let s = Store::open_in_memory().unwrap();
    for c in engine::Steer::ALL {
        s.conn().execute(&format!("UPDATE tasks SET {0} = {0} + 1", c.as_str()), []).unwrap();
    }
}

#[test]
fn live_tracking_reads_prompts_like_a_full_rebuild() {
    // Synced after every reply, as the app does: each follow-up must still know what it answered.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.jsonl");
    let ts = rfc3339(Timestamp::now());
    let steps = [
        cc_user("u1", &ts, "add a CSV export to src/report.ts") + &cc_ai("claude-opus-5-5", &ts, "Done."),
        cc_user("u2", &ts, "still not working") + &cc_ai("claude-opus-5-5", &ts, "Fixed the header row."),
        cc_user("u3", &ts, "also, it needs to work offline") + &cc_ai("claude-opus-5-5", &ts, "Added a cache."),
        cc_user("u4", &ts, "thanks") + &cc_ai("claude-opus-5-5", &ts, "Anytime."),
    ];
    std::fs::write(&path, "").unwrap();
    let mut live = Store::open_in_memory().unwrap();
    let all = claude_code(&dir);
    live.allow("claude-code", None).unwrap();
    for step in &steps {
        append(&path, step);
        sync(&mut live, &all).unwrap();
    }
    let mut whole = Store::open_in_memory().unwrap();
    whole.allow("claude-code", None).unwrap();
    sync(&mut whole, &all).unwrap();
    for b in [stats(&live).prompts, stats(&whole).prompts] {
        assert_eq!((b.tasks, b.landed), (1, 0));
        assert_eq!((b.steering["ai_wrong"], b.steering["added"]), (1, 1));
    }
}

#[test]
fn no_tip_once_every_signal_is_common() {
    let mut s = Store::open_in_memory().unwrap();
    let t = now_ts(0);
    let all_five = "In `src/a.ts` it says \"Bad thing happened\" but should return 200. Don't touch the API because our users rely on it.";
    ingest(&mut s, "f", (0..4).map(|i| opener(all_five, &format!("c{i}"), &t, &format!("c{i}"))).collect());
    let b = stats(&s).prompts;
    assert_eq!(b.grades.get("sharp"), Some(&4));
    assert_eq!(b.tip, None);
}

#[test]
fn a_window_moves_the_counts_and_the_score() {
    let s = Store::open_in_memory().unwrap();
    // A fixed Sunday, so the rows 1-3 days back stay in one Monday week whatever day the test runs.
    let today = || "2026-11-01".parse::<Date>().unwrap();
    let day = |ago: i64| (today() - ago.days()).to_string();
    let count = |ago: i64, kind: &str, n: i64| {
        s.conn()
            .execute(
                "INSERT INTO daily (day, source, provider, family, version, kind, category, n)
                 VALUES (?1, 'claude-code', 'Anthropic', 'Claude Opus', '5.5', ?2, ?3, ?4)",
                rusqlite::params![day(ago), kind, if kind == "message" { "" } else { "made_it_up" }, n],
            )
            .unwrap();
    };
    for ago in [1, 20, 200] {
        count(ago, "message", 10);
        count(ago, "confirmed", 2);
    }
    for ago in [2, 3, 15, 16, 17, 18, 19, 21, 22, 23, 24, 300] {
        s.conn()
            .execute(
                "INSERT INTO tasks (day, source, session, provider, family, version, signals, messages)
                 VALUES (?1, 'claude-code', 's', 'Anthropic', 'Claude Opus', '5.5', 4, 2)",
                [day(ago)],
            )
            .unwrap();
    }
    let all = s.stats(&Filter::default(), today()).unwrap();
    let week = s.stats(&Filter { since: Some(today() - 6.days()), ..Default::default() }, today()).unwrap();
    assert_eq!((all.messages, all.corrections, all.prompts.tasks), (30, 6, 12));
    assert_eq!((week.messages, week.corrections, week.prompts.tasks), (10, 2, 2), "counts follow the window");
    assert_eq!(week.weekly.len(), 1);
    // Tasks land in the week they started; all 12 here continued and nothing steered them.
    let continued: i64 = all.weekly.iter().map(|w| w.continued).sum();
    let landed: i64 = all.weekly.iter().map(|w| w.landed).sum();
    assert_eq!((continued, landed), (12, 12), "weekly tasks add up to the scorecard's");
    // The score follows the window too: 2 tasks this week, too few to score.
    assert_eq!((week.prompts.window_tasks, week.overall.score, week.overall.corrections), (2, None, 2));
    assert_eq!(all.prompts.window_tasks, 11, "no window: the last 28 days");
    let year = s.stats(&Filter { since: Some(today() - 364.days()), ..Default::default() }, today()).unwrap();
    assert_eq!((year.prompts.window_tasks, year.overall.corrections), (12, 6));
    assert_eq!(week.corrections_last_7d, all.corrections_last_7d, "this week never moves");
}

#[test]
fn the_hall_of_fame_keeps_the_best_few_per_award() {
    let s = Store::open_in_memory().unwrap();
    let event =
        |id: i64, label: &str, category: &str, human: Option<&str>, ai: Option<&str>, pinned: bool, ts: &str| {
            s.conn()
            .execute(
                "INSERT INTO events (id, ts, day, source, session, provider, family, version, label, category, level,
                   human_snip, ai_snip, pinned, seen_key)
                 VALUES (?1, ?2, substr(?2, 1, 10), 'claude-code', 's', 'Anthropic', 'Claude Opus', '5.5', ?3, ?4,
                   'snippet', ?5, ?6, ?7, ?1)",
                rusqlite::params![id, ts, label, category, human, ai, pinned],
            )
            .unwrap();
        };
    let punchy = "that endpoint doesn't exist, you made it up out of thin air";
    event(1, "claimed", "made_it_up", Some(punchy), Some("Let me check."), false, "2026-10-20T10:00:00Z");
    event(2, "confirmed", "made_it_up", Some(punchy), Some("You're right."), false, "2026-10-01T10:00:00Z");
    event(3, "confirmed", "made_it_up", Some("no"), Some("You're right."), false, "2026-10-21T10:00:00Z");
    event(4, "claimed", "made_it_up", Some("meh"), None, true, "2026-09-01T10:00:00Z");
    for id in 10..20 {
        event(id, "claimed", "still_broken", Some("still broken"), None, false, "2026-10-10T10:00:00Z");
    }
    event(
        30,
        "humbled",
        "",
        Some("use the old flag"),
        Some("Actually, that flag was removed."),
        false,
        "2026-10-22T10:00:00Z",
    );
    let hall = stats(&s).hall_of_fame;
    let ids = |cat: &str| hall.iter().filter(|e| e.category == cat).map(|e| e.id).collect::<Vec<_>>();
    // Pinned first; then admitted beats claimed; then the punchier line; then the newest.
    assert_eq!(ids("made_it_up"), [4, 2, 3, 1]);
    assert_eq!(ids("still_broken").len(), 5, "the best few per award, not all of them");
    assert_eq!(ids(""), [30], "being humbled is an award too");
}

#[test]
fn an_empty_key_file_is_unusable_and_replaced_only_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("noactually.db");
    let key = db.with_file_name(CARD_KEY_FILE);
    std::fs::write(&key, "").unwrap();
    assert_eq!(card_secret(&db, false).unwrap(), None, "nothing to seal with");
    assert_eq!(std::fs::read(&key).unwrap(), b"", "and asking doesn't write");
    let made = card_secret(&db, true).unwrap().unwrap();
    assert_eq!(made.len(), 32);
    assert_eq!(std::fs::read(&key).unwrap(), made, "replaced in one step");
    assert_eq!(card_secret(&db, true).unwrap().unwrap(), made, "and then kept");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600, "owner-only");
    }
}

#[test]
fn many_first_runs_at_once_end_with_the_same_secret() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("app").join("noactually.db");
        let start = std::sync::Barrier::new(16);
        let secrets: Vec<Vec<u8>> = std::thread::scope(|s| {
            let runs: Vec<_> = (0..16)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        card_secret(&db, true).unwrap().unwrap()
                    })
                })
                .collect();
            runs.into_iter().map(|r| r.join().unwrap()).collect()
        });
        assert_eq!(secrets[0].len(), 32);
        assert!(secrets.iter().all(|s| *s == secrets[0]), "every run got the winner's secret");
        assert_eq!(std::fs::read(db.with_file_name(CARD_KEY_FILE)).unwrap(), secrets[0]);
        let files: Vec<_> = std::fs::read_dir(db.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(files, [CARD_KEY_FILE], "no temporary files are left behind");
    }
}

#[test]
fn card_secret_is_made_once_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("app").join("noactually.db");
    assert_eq!(card_secret(&db, false).unwrap(), None, "only the helper makes it");
    let made = card_secret(&db, true).unwrap().unwrap();
    assert_eq!(made.len(), 32);
    assert_eq!(card_secret(&db, true).unwrap().unwrap(), made, "never overwritten");
    assert_eq!(card_secret(&db, false).unwrap().unwrap(), made);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::metadata(db.with_file_name(CARD_KEY_FILE)).unwrap().permissions().mode();
        assert_eq!(perms & 0o777, 0o600, "owner-only");
    }
}

#[test]
fn a_later_admission_is_the_text_kept() {
    let mut s = Store::open_in_memory().unwrap();
    let mut t = turn("no, that's wrong", "Let me check.", "m", &now_ts(0), "k");
    t.turn.later_ai = vec!["You're right, it was stale.".into()];
    ingest(&mut s, "f", vec![t]);
    let ai: String = s.conn.query_row("SELECT ai_snip FROM events", [], |r| r.get(0)).unwrap();
    assert!(ai.contains("it was stale"), "{ai}");
}

#[test]
fn a_message_waits_for_the_ai_to_finish_and_gets_its_later_admission() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.jsonl");
    let ts = rfc3339(Timestamp::now());
    let body = cc_ai("claude-opus-5-5", &ts, "It's fixed.")
        + &cc_user("u1", &ts, "are you sure?")
        + &cc_ai("claude-opus-5-5", &ts, "Let me check.");
    std::fs::write(&path, body).unwrap();
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().messages, 0, "it may still be working");

    let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(cc_ai("claude-opus-5-5", &ts, "You're right, it was stale.").as_bytes()).unwrap();
    f.write_all(cc_user("u2", &ts, "thanks").as_bytes()).unwrap();
    drop(f);
    let r = sync(&mut s, &all).unwrap();
    assert_eq!((r.messages, r.corrections), (1, 1), "counted once, with what it found");
}

fn corrections_in_daily(s: &Store) -> i64 {
    let q = "SELECT coalesce(sum(n), 0) FROM daily WHERE kind <> 'message'";
    s.conn.query_row(q, [], |r| r.get(0)).unwrap()
}

#[test]
fn a_rebuild_doesnt_count_a_forked_chat_twice() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    let opening = cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts);
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    // The original is read first, then a fork that sorts before it copies its messages.
    write_settled(&dir.path().join("z-original.jsonl"), opening.clone());
    sync(&mut s, &all).unwrap();
    write_settled(&dir.path().join("a-fork.jsonl"), opening + &cc_correction("u2", &ts));
    sync(&mut s, &all).unwrap();
    let (before, daily) = (kept_counts(&s), corrections_in_daily(&s));
    assert_eq!(before.1, 2);

    for _ in 0..2 {
        s.set_setting("rules_version", "1").unwrap();
        assert!(sync(&mut s, &all).unwrap().rescored);
        let after = kept_counts(&s);
        assert_eq!((after.0, after.1, after.3), (before.0, before.1, before.3), "the original adds nothing");
        assert_eq!(after.2, 1, "and the fork is the one chat that holds them");
        assert_eq!(corrections_in_daily(&s), daily);
        let copies: i64 =
            s.conn.query_row("SELECT count(*) - count(DISTINCT seen_key) FROM events", [], |r| r.get(0)).unwrap();
        assert_eq!(copies, 0);
    }
}

#[test]
fn a_day_read_again_takes_the_new_message_count() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    write_settled(&dir.path().join("a.jsonl"), cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();
    let messages = |s: &Store| -> i64 {
        s.conn.query_row("SELECT sum(n) FROM daily WHERE kind = 'message'", [], |r| r.get(0)).unwrap()
    };
    let before = messages(&s);
    // Counted under a name the new rules no longer give: it must not be added on top.
    s.conn.execute("UPDATE daily SET family = 'Old name' WHERE kind = 'message'", []).unwrap();
    s.set_setting("rules_version", "1").unwrap();
    sync(&mut s, &all).unwrap();
    assert_eq!(messages(&s), before);
}

#[test]
fn a_rebuild_never_keeps_more_text_than_a_correction_had() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    write_settled(&dir.path().join("a.jsonl"), cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.set_retention(Retention { level: Level::Category, ..Retention::default() }).unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();

    s.set_retention(Retention { level: Level::Full, ..Retention::default() }).unwrap();
    s.set_setting("rules_version", "1").unwrap();
    sync(&mut s, &all).unwrap();
    let (level, snip): (String, Option<String>) =
        s.conn.query_row("SELECT level, human_snip FROM events", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((level.as_str(), snip), ("category", None));
}

#[test]
fn stored_text_is_redacted_again_once_when_redaction_improves() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    write_settled(&dir.path().join("a.jsonl"), cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();
    s.conn.execute("UPDATE events SET human_snip = 'mail pat@example.com', pinned = 1", []).unwrap();
    s.set_setting(REDACTION_KEY, "1").unwrap();
    sync(&mut s, &all).unwrap();
    let snip: String = s.conn.query_row("SELECT human_snip FROM events", [], |r| r.get(0)).unwrap();
    assert_eq!(snip, "mail [email]");
    assert_eq!(s.get_setting(REDACTION_KEY).unwrap(), Some(engine::REDACTION_VERSION.to_string()));
}

#[test]
fn a_rebuild_cut_short_counts_as_rescored_when_it_finishes() {
    let mut s = Store::open_in_memory().unwrap();
    s.set_setting(REBUILDING_KEY, "1").unwrap();
    assert!(s.rebuild_due().unwrap());
    assert!(sync(&mut s, &[]).unwrap().rescored);
    assert!(!s.rebuild_due().unwrap());
}

#[test]
fn a_pass_stops_writing_a_source_forgotten_from_another_process() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    assert!(s.still_allowed("claude-code").unwrap());
    s.forget("claude-code").unwrap();
    assert!(!s.still_allowed("claude-code").unwrap());
    assert_eq!(sync(&mut s, &claude_code(&dir)).unwrap().files_read, 0);
}

#[test]
fn a_backup_is_made_daily_and_goes_when_text_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join(DB_FILE);
    let s = Store::open(&db).unwrap();
    let backup = db.with_file_name(BACKUP_FILE);
    s.backup_if_due().unwrap();
    assert!(backup.exists());
    assert!(Store::open(&backup).is_ok(), "it's a working database");
    let made = std::fs::metadata(&backup).unwrap().modified().unwrap();
    s.backup_if_due().unwrap();
    assert_eq!(std::fs::metadata(&backup).unwrap().modified().unwrap(), made, "once a day");
    s.flush_deleted().unwrap();
    assert!(!backup.exists(), "it would still hold what was deleted");
}

#[test]
fn a_pinned_correction_a_fork_read_again_counts_once() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    let opening = cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts);
    let (original, fork) = (dir.path().join("z-original.jsonl"), dir.path().join("a-fork.jsonl"));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.allow("claude-code", None).unwrap();
    write_settled(&original, opening.clone());
    sync(&mut s, &all).unwrap();
    write_settled(&fork, opening);
    sync(&mut s, &all).unwrap();
    s.conn.execute("UPDATE events SET pinned = 1", []).unwrap();
    let daily = corrections_in_daily(&s);

    std::fs::remove_file(&original).unwrap();
    s.set_setting("rules_version", "1").unwrap();
    sync(&mut s, &all).unwrap();
    assert_eq!(corrections_in_daily(&s), daily, "the fork brought it back, so the pin doesn't add it again");
}

#[test]
fn the_backup_outlives_the_cleaning_of_stored_text_before_a_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(1));
    let chats = dir.path().join("chats");
    std::fs::create_dir(&chats).unwrap();
    write_settled(&chats.join("a.jsonl"), cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts));
    let all: Vec<Box<dyn Source>> = vec![sources::claude_code_at(dir.path().to_path_buf())];
    let db = dir.path().join(DB_FILE);
    let mut s = Store::open(&db).unwrap();
    s.allow("claude-code", None).unwrap();
    sync(&mut s, &all).unwrap();
    s.conn.execute("UPDATE events SET human_snip = 'mail pat@example.com'", []).unwrap();
    s.set_setting(REDACTION_KEY, "1").unwrap();
    s.set_setting("rules_version", "1").unwrap();
    assert!(sync(&mut s, &all).unwrap().rescored);
    assert!(db.with_file_name(BACKUP_FILE).exists());
}

#[test]
fn a_file_that_cant_be_read_is_tried_again_only_when_it_changes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("conversations.json");
    std::fs::write(&file, "not json").unwrap();
    let all = sources::all();
    let mut s = Store::open_in_memory().unwrap();
    s.import("chatgpt-export", &file.to_string_lossy()).unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().errors.len(), 1);
    assert_eq!(sync(&mut s, &all).unwrap().errors.len(), 0, "the same bytes fail the same way");
    std::fs::write(&file, "still not json!").unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().errors.len(), 1);
}

// ---- the privacy steps PRIVACY.md promises ----------------------------------------------------

#[test]
fn a_sync_steps_old_text_down_in_the_same_pass() {
    let dir = tempfile::tempdir().unwrap();
    let ts = rfc3339(Timestamp::now() - SignedDuration::from_hours(24 * 40));
    write_settled(&dir.path().join("a.jsonl"), cc_ai("claude-opus-5-5", &ts, "hi") + &cc_correction("u1", &ts));
    let all = claude_code(&dir);
    let mut s = Store::open_in_memory().unwrap();
    s.set_retention(Retention { level: Level::Full, full_days: 30, snippet_days: 365 }).unwrap();
    s.allow("claude-code", None).unwrap();
    assert_eq!(sync(&mut s, &all).unwrap().corrections, 1);
    // Ingested at Full, so only the sweep at the end of the sync can have taken the full text away.
    let (level, full, snip): (String, Option<String>, Option<String>) = s
        .conn
        .query_row("SELECT level, human_full, human_snip FROM events", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    assert_eq!(level, "snippet");
    assert_eq!(full, None, "the full text is gone");
    assert!(snip.is_some(), "the snippet stays until it is older than its own limit");
}

#[test]
fn a_sweep_that_deletes_text_empties_the_write_ahead_log() {
    let dir = tempfile::tempdir().unwrap();
    let wal_path = dir.path().join("t.db-wal");
    let wal = || std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    let mut s = Store::open(&dir.path().join("t.db")).unwrap();
    s.set_retention(Retention { level: Level::Full, full_days: 30, snippet_days: 365 }).unwrap();
    ingest(&mut s, "f", vec![turn("no, that's wrong", "You're right.", "m", &now_ts(60), "old")]);
    assert!(wal() > 0, "the text is in the log before the sweep");
    assert_eq!(s.sweep(Timestamp::now()).unwrap(), 1, "the full text was stepped down");
    assert_eq!(wal(), 0, "and no copy of it lingers in the log");
}

#[test]
fn redaction_runs_again_over_the_corrections_a_rebuild_set_aside() {
    let mut s = Store::open_in_memory().unwrap();
    s.set_retention(Retention { level: Level::Full, ..Retention::default() }).unwrap();
    ingest(&mut s, "f", vec![turn("no, that's wrong", "You're right.", "m", &now_ts(1), "k")]);
    // A rebuild's set-aside copy, written with an older, weaker redaction.
    s.conn.execute("INSERT INTO kept_events SELECT * FROM events", []).unwrap();
    s.conn.execute("DELETE FROM events", []).unwrap();
    s.conn
        .execute("UPDATE kept_events SET human_full = 'mail pat@example.com', human_snip = 'mail pat@example.com'", [])
        .unwrap();
    s.set_setting(REDACTION_KEY, "1").unwrap();
    s.redact_stored_text().unwrap();
    let (full, snip): (String, String) =
        s.conn.query_row("SELECT human_full, human_snip FROM kept_events", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((full.as_str(), snip.as_str()), ("mail [email]", "mail [email]"));
}

// ---- Forget touches only its own source -------------------------------------------------------

/// Every table with a `source` column (the sources table itself keeps it as `id`), with its columns
/// and declared types, read from the schema so a table added later is covered too.
fn tables_with_a_source(s: &Store) -> Vec<(String, Vec<(String, String)>)> {
    let names: Vec<String> = {
        let mut q = s
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap();
        q.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    names
        .into_iter()
        .filter_map(|name| {
            let mut q = s.conn.prepare(&format!("PRAGMA table_info({name})")).unwrap();
            let cols: Vec<(String, String)> = q
                .query_map([], |r| Ok((r.get(1)?, r.get::<_, String>(2)?.to_uppercase())))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            cols.iter().any(|(c, _)| c == "source").then_some((name, cols))
        })
        .collect()
}

/// One made-up row for `source` in every table that has a `source` column, each value different.
fn seed_every_source_table(s: &Store, source: &str) {
    for (n, (table, cols)) in tables_with_a_source(s).into_iter().enumerate() {
        let values: Vec<String> = cols
            .iter()
            .map(|(col, ty)| match (col.as_str(), ty.contains("INT")) {
                ("source", _) => format!("'{source}'"),
                (_, true) => format!("{}", 1000 + n * 10 + usize::from(source == "b")),
                _ => format!("'{col}-{table}-{source}'"),
            })
            .collect();
        s.conn.execute(&format!("INSERT INTO {table} VALUES ({})", values.join(", ")), []).unwrap();
    }
}

fn rows_of(s: &Store, table: &str, source: &str) -> i64 {
    s.conn.query_row(&format!("SELECT COUNT(*) FROM {table} WHERE source = ?1"), [source], |r| r.get(0)).unwrap()
}

#[test]
fn forgetting_one_source_leaves_every_row_of_the_other() {
    let mut s = Store::open_in_memory().unwrap();
    for id in ["a", "b"] {
        s.allow(id, None).unwrap();
        seed_every_source_table(&s, id);
    }
    let named = [
        "events",
        "daily",
        "sessions",
        "tasks",
        "seen",
        "tips",
        "tip_chats",
        "report_cards",
        "files",
        "rebuild_read",
        "kept_events",
        "kept_daily",
        "kept_sessions",
        "kept_tasks",
        "kept_seen",
        "kept_tips",
        "kept_tip_chats",
    ];
    for table in named {
        assert_eq!((rows_of(&s, table, "a"), rows_of(&s, table, "b")), (1, 1), "{table} was seeded");
    }
    s.forget("a").unwrap();
    for table in named {
        assert_eq!((rows_of(&s, table, "a"), rows_of(&s, table, "b")), (0, 1), "{table}");
    }
    let ids: Vec<String> = {
        let mut q = s.conn.prepare("SELECT id FROM sources").unwrap();
        q.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    assert_eq!(ids, ["b"], "b's consent stays");
}

#[test]
fn forget_clears_the_source_in_every_table_that_has_one_and_nothing_else() {
    let mut s = Store::open_in_memory().unwrap();
    for id in ["a", "b"] {
        s.allow(id, None).unwrap();
        seed_every_source_table(&s, id);
    }
    let tables = tables_with_a_source(&s);
    assert!(
        tables.len() >= 15,
        "the schema has many tables with a source: {:?}",
        tables.iter().map(|t| &t.0).collect::<Vec<_>>()
    );
    s.forget("a").unwrap();
    for (table, _) in &tables {
        assert_eq!(rows_of(&s, table, "a"), 0, "{table} still has rows from the forgotten source");
        assert_eq!(rows_of(&s, table, "b"), 1, "{table} lost rows from the other source");
    }
}

// ---- consent cutoffs ----------------------------------------------------------------------------

#[test]
fn a_message_on_the_backfill_day_is_kept_and_one_just_before_it_is_not() {
    let day = jiff::civil::date(2026, 6, 15);
    let midnight = day.to_zoned_datetime(sources::time::local_zone()).unwrap().timestamp();
    let state = SourceState { backfill_since: Some(day), ..test_source() };
    assert!(state.wants(midnight), "the first moment of the day counts");
    assert!(state.wants(midnight + SignedDuration::from_hours(12)));
    assert!(!state.wants(midnight - SignedDuration::from_secs(1)), "the last moment of the day before does not");
}

#[test]
fn a_message_at_the_from_now_on_moment_is_kept_and_one_just_before_it_is_not() {
    let at = "2026-06-15T12:00:00Z".parse::<Timestamp>().unwrap();
    let state = SourceState { start_after: Some(at), ..test_source() };
    assert!(!state.wants(at - SignedDuration::from_secs(1)));
    assert!(state.wants(at), "exactly at the moment counts");
    assert!(state.wants(at + SignedDuration::from_secs(1)));
}
