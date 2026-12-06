//! T074 (phần lõi thuần): máy trạng thái lần kích hoạt với đồng hồ/idle/khoá giả + tải `schedules.yaml`.
//! Các dòng quickstart §M5 cần engine/tiến trình thật (T073) không nằm ở đây.
use chrono::{DateTime, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, Offset, TimeDelta, TimeZone, Utc};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use teach_core::scheduler::*;
use teach_core::skill::Skill;
use teach_core::store::{ScheduleSettings, Store};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Tmp {
        let p = std::env::temp_dir().join(format!(
            "teach-sched-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        _ = fs::remove_dir_all(&self.0);
    }
}

fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
}

fn vn() -> FixedOffset {
    FixedOffset::east_opt(7 * 3600).unwrap()
}

fn cfg() -> Config {
    Config::from(&ScheduleSettings::default())
}

fn sched(id: &str, skill: &str, when: &str) -> Schedule {
    Schedule {
        id: id.into(),
        skill: skill.into(),
        inputs: Default::default(),
        when: when.into(),
        wait_window_minutes: 120,
        enabled: true,
    }
}

fn min(n: i64) -> TimeDelta {
    TimeDelta::minutes(n)
}

struct World<Tz: TimeZone>
where
    Tz::Offset: fmt::Display,
{
    m: Machine<Tz>,
    now: DateTime<Utc>,
    idle: TimeDelta,
    locked: bool,
    run_active: bool,
    ready: HashSet<String>,
    scheds: Vec<Schedule>,
    log: Vec<Output>,
}

impl<Tz: TimeZone> World<Tz>
where
    Tz::Offset: fmt::Display,
{
    fn new(tz: Tz, scheds: Vec<Schedule>, now: DateTime<Utc>) -> World<Tz> {
        World::with_config(tz, scheds, now, cfg())
    }

    fn restored(tz: Tz, scheds: Vec<Schedule>, now: DateTime<Utc>, history: &[Record]) -> World<Tz> {
        let mut w = World::build(tz, scheds, now, cfg(), history);
        w.tick();
        w
    }

    fn with_config(tz: Tz, scheds: Vec<Schedule>, now: DateTime<Utc>, config: Config) -> World<Tz> {
        let mut w = World::build(tz, scheds, now, config, &[]);
        w.tick();
        w
    }

    fn build(tz: Tz, scheds: Vec<Schedule>, now: DateTime<Utc>, config: Config, history: &[Record]) -> World<Tz> {
        let ready = scheds.iter().map(|s| s.skill.clone()).collect();
        let mut m = Machine::new(tz, config);
        m.restore(history);
        World { m, now, idle: min(10), locked: false, run_active: false, ready, scheds, log: Vec::new() }
    }

    fn tick(&mut self) -> Vec<Output> {
        let ready = &self.ready;
        let f = |n: &str| ready.contains(n);
        let env =
            Env { now: self.now, idle: self.idle, locked: self.locked, run_active: self.run_active, skill_ready: &f };
        let out = self.m.tick(&self.scheds, &env);
        self.log.extend(out.clone());
        out
    }

    fn run_until(&mut self, to: DateTime<Utc>, step_secs: i64) -> Vec<Output> {
        let mut all = Vec::new();
        while self.now < to {
            self.now = (self.now + TimeDelta::seconds(step_secs)).min(to);
            all.extend(self.tick());
        }
        all
    }

    fn run_now(&mut self, prompt: u64) -> Result<Vec<Output>, Invalid> {
        let ready = &self.ready;
        let f = |n: &str| ready.contains(n);
        let env =
            Env { now: self.now, idle: self.idle, locked: self.locked, run_active: self.run_active, skill_ready: &f };
        let out = self.m.run_now(prompt, &env)?;
        self.log.extend(out.clone());
        Ok(out)
    }

    fn postpone(&mut self, prompt: u64, minutes: u32) -> Vec<Output> {
        let out = self.m.postpone(prompt, minutes, self.now).unwrap();
        self.log.extend(out.clone());
        out
    }

    fn skip(&mut self, prompt: u64) -> Vec<Output> {
        let out = self.m.skip(prompt, self.now).unwrap();
        self.log.extend(out.clone());
        out
    }

    fn start_runs(&self) -> usize {
        self.log.iter().filter(|o| matches!(o, Output::StartRun { .. })).count()
    }
}

fn asks(out: &[Output]) -> Vec<(u64, Key)> {
    out.iter()
        .filter_map(|o| match o {
            Output::Ask { prompt, key, .. } => Some((*prompt, key.clone())),
            _ => None,
        })
        .collect()
}

fn closes(out: &[Output]) -> Vec<(u64, CloseReason)> {
    out.iter()
        .filter_map(|o| match o {
            Output::ClosePrompt { prompt, reason, .. } => Some((*prompt, *reason)),
            _ => None,
        })
        .collect()
}

fn events(out: &[Output]) -> Vec<Event> {
    out.iter()
        .filter_map(|o| match o {
            Output::History(r) => Some(r.event),
            _ => None,
        })
        .collect()
}

fn records(out: &[Output]) -> Vec<Record> {
    out.iter()
        .filter_map(|o| match o {
            Output::History(r) => Some(r.clone()),
            _ => None,
        })
        .collect()
}

fn due_key(schedule: &str, due: DateTime<Utc>) -> Key {
    Key { schedule: schedule.into(), due }
}

const DAILY_8: &str = "0 8 * * *";

fn daily_world(start: DateTime<Utc>) -> World<FixedOffset> {
    World::new(vn(), vec![sched("s1", "a", DAILY_8)], start)
}

const DUE: (i32, u32, u32, u32, u32, u32) = (2026, 11, 30, 1, 0, 0);

fn due() -> DateTime<Utc> {
    let (y, mo, d, h, mi, s) = DUE;
    utc(y, mo, d, h, mi, s)
}

#[test]
fn idle_machine_asks_within_30s_and_never_runs_without_run_now() {
    let mut w = World::new(vn(), vec![sched("s5", "a", "*/5 * * * *")], utc(2026, 11, 30, 1, 0, 7));
    let out = w.run_until(utc(2026, 11, 30, 1, 5, 20), 15);
    let a = asks(&out);
    assert_eq!(a.len(), 1);
    let due5 = utc(2026, 11, 30, 1, 5, 0);
    assert_eq!(a[0].1, due_key("s5", due5));
    assert_eq!(events(&out), vec![Event::Asking]);
    let first_tick_after_due = utc(2026, 11, 30, 1, 5, 7);
    assert!(first_tick_after_due - due5 <= TimeDelta::seconds(30));
    assert!(
        out.iter()
            .any(|o| matches!(o, Output::Ask { deadline, .. } if *deadline == due5 + min(5) + TimeDelta::seconds(7)))
    );
    assert_eq!(w.start_runs(), 0);

    let out = w.run_now(a[0].0).unwrap();
    assert_eq!(w.start_runs(), 1);
    assert!(
        matches!(&out[1], Output::History(r) if r.event == Event::RunStarted),
        "history is written before the run starts"
    );
    assert!(matches!(&out[2], Output::StartRun { key, .. } if key == &a[0].1));
    assert_eq!(events(&out), vec![Event::RunStarted]);
    assert_eq!(w.m.state_of(&a[0].1), Some(State::Running));
}

#[test]
fn ask_is_sent_even_when_user_is_active() {
    let mut w = daily_world(due() - min(5));
    w.idle = TimeDelta::zero();
    let out = w.run_until(due() + TimeDelta::seconds(20), 15);
    assert_eq!(asks(&out).len(), 1);
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn unanswered_ask_expires_then_reasks_only_after_idle_threshold() {
    let mut w = daily_world(due() - min(5));
    w.idle = TimeDelta::zero();
    let first = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;

    let out = w.run_until(due() + min(5) + TimeDelta::seconds(15), 15);
    assert_eq!(closes(&out), vec![(first, CloseReason::Expired)]);
    assert!(asks(&out).is_empty());
    assert_eq!(w.m.state_of(&due_key("s1", due())), Some(State::Asking));
    assert_eq!(w.m.open_prompt_of(&due_key("s1", due())), None);

    w.idle = min(2);
    assert!(asks(&w.run_until(due() + min(8), 15)).is_empty());

    w.idle = min(3);
    let out = w.run_until(due() + min(8) + TimeDelta::seconds(15), 15);
    let again = asks(&out);
    assert_eq!(again.len(), 1);
    assert_ne!(again[0].0, first);
    assert_eq!(w.run_now(first), Err(Invalid));
    assert_eq!(w.start_runs(), 0);
    assert!(w.run_now(again[0].0).is_ok());
    assert_eq!(w.start_runs(), 1);
}

#[test]
fn ask_deadline_is_capped_by_wait_window() {
    let mut s = sched("s1", "a", DAILY_8);
    s.wait_window_minutes = 3;
    let mut w = World::new(vn(), vec![s], due() - min(1));
    let out = w.run_until(due() + TimeDelta::seconds(15), 15);
    assert!(out.iter().any(|o| matches!(o, Output::Ask { deadline, .. } if *deadline == due() + min(3))));
    let out = w.run_until(due() + min(3) + TimeDelta::seconds(15), 15);
    assert_eq!(closes(&out).iter().map(|c| c.1).collect::<Vec<_>>(), vec![CloseReason::Expired]);
    assert_eq!(events(&out), vec![Event::Missed]);
    assert_eq!(w.m.state_of(&due_key("s1", due())), None);
}

#[test]
fn postpone_reasks_after_n_minutes_and_records_minutes() {
    let mut w = daily_world(due() - min(1));
    let p = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;
    let postponed_at = w.now;
    let out = w.postpone(p, 10);
    assert_eq!(closes(&out), vec![(p, CloseReason::Answered)]);
    let rec = &records(&out)[0];
    assert_eq!((rec.event, rec.minutes), (Event::Postponed, Some(10)));
    assert_eq!(w.m.state_of(&due_key("s1", due())), Some(State::Postponed));

    assert!(asks(&w.run_until(postponed_at + min(10) - TimeDelta::seconds(15), 15)).is_empty());
    let out = w.run_until(postponed_at + min(10), 15);
    assert_eq!(asks(&out).len(), 1);
    assert_eq!(events(&out), vec![Event::Asking]);
    assert_eq!(w.postpone_zero_is_invalid(), Err(Invalid));
}

impl<Tz: TimeZone> World<Tz>
where
    Tz::Offset: fmt::Display,
{
    fn postpone_zero_is_invalid(&mut self) -> Result<Vec<Output>, Invalid> {
        let p = self.m.open_prompt_of(&due_key("s1", due())).unwrap();
        self.m.postpone(p, 0, self.now)
    }
}

#[test]
fn skip_ends_occurrence_with_user_reason() {
    let mut w = daily_world(due() - min(1));
    let p = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;
    let out = w.skip(p);
    let rec = &records(&out)[0];
    assert_eq!((rec.event, rec.reason), (Event::Skipped, Some(SkipReason::User)));
    assert_eq!(w.m.state_of(&due_key("s1", due())), None);
    assert_eq!(w.run_now(p), Err(Invalid));
    assert!(asks(&w.run_until(due() + min(30), 15)).is_empty());
}

#[test]
fn locked_through_due_then_unlocked_within_window_asks_right_away() {
    let mut w = daily_world(due() - min(1));
    w.locked = true;
    let out = w.run_until(due() + min(90), 60);
    assert_eq!(events(&out), vec![Event::WaitingUnlock]);
    assert!(asks(&out).is_empty());
    assert_eq!(w.m.state_of(&due_key("s1", due())), Some(State::WaitingUnlock));

    w.locked = false;
    let out = w.run_until(w.now + TimeDelta::seconds(15), 15);
    assert_eq!(asks(&out).len(), 1);
    assert_eq!(events(&out), vec![Event::Asking]);
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn locked_past_wait_window_is_missed_and_not_asked_after_unlock() {
    let mut w = daily_world(due() - min(1));
    w.locked = true;
    let out = w.run_until(due() + min(121), 60);
    assert_eq!(events(&out), vec![Event::WaitingUnlock, Event::Missed]);
    assert_eq!(w.m.state_of(&due_key("s1", due())), None);
    w.locked = false;
    let out = w.run_until(w.now + min(5), 15);
    assert!(asks(&out).is_empty());
    assert!(events(&out).is_empty());
}

#[test]
fn run_now_while_locked_waits_for_unlock_instead_of_running() {
    let mut w = daily_world(due() - min(1));
    let p = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;
    w.locked = true;
    let out = w.run_now(p).unwrap();
    assert_eq!(events(&out), vec![Event::WaitingUnlock]);
    assert_eq!(w.start_runs(), 0);
    w.locked = false;
    let out = w.run_until(w.now + TimeDelta::seconds(15), 15);
    assert_eq!(asks(&out).len(), 1);
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn run_now_after_prompt_deadline_is_invalid_and_tick_records_missed() {
    let mut s = sched("s1", "a", DAILY_8);
    s.wait_window_minutes = 120;
    let mut w = World::new(vn(), vec![s], due() - min(1));
    let p = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;
    w.now = due() + min(121);
    assert!(w.run_now(p).is_err());
    let out = w.run_until(w.now + TimeDelta::seconds(15), 15);
    assert!(events(&out).contains(&Event::Missed));
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn other_skill_running_queues_and_asks_only_after_it_finishes() {
    let mut w = World::new(vn(), vec![sched("b-sched", "b", DAILY_8)], due() - min(10));
    w.run_active = true;
    let out = w.run_until(due() + min(10), 15);
    assert_eq!(events(&out), vec![Event::Queued]);
    assert!(asks(&out).is_empty());
    assert_eq!(w.m.state_of(&due_key("b-sched", due())), Some(State::Queued));

    w.run_active = false;
    let out = w.run_until(w.now + TimeDelta::seconds(15), 15);
    assert_eq!(asks(&out).len(), 1);
    assert_eq!(asks(&out)[0].1, due_key("b-sched", due()));
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn run_now_while_other_run_active_queues() {
    let mut w = daily_world(due() - min(1));
    let p = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;
    w.run_active = true;
    let out = w.run_now(p).unwrap();
    assert_eq!(events(&out), vec![Event::Queued]);
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn new_due_while_own_run_is_running_is_queued_not_superseding_it() {
    let mut w = World::new(vn(), vec![sched("s5", "a", "*/5 * * * *")], utc(2026, 11, 30, 1, 0, 7));
    let p = asks(&w.run_until(utc(2026, 11, 30, 1, 5, 20), 15))[0].clone();
    w.run_now(p.0).unwrap();
    w.run_active = true;
    let out = w.run_until(utc(2026, 11, 30, 1, 10, 20), 15);
    assert_eq!(events(&out), vec![Event::Queued]);
    assert_eq!(w.m.state_of(&p.1), Some(State::Running));
    assert_eq!(w.m.state_of(&due_key("s5", utc(2026, 11, 30, 1, 10, 0))), Some(State::Queued));
    assert!(closes(&out).is_empty());

    let fin = w.m.run_finished(&p.1, "succeeded", w.now);
    assert_eq!(records(&fin)[0].status.as_deref(), Some("succeeded"));
    w.run_active = false;
    let out = w.run_until(w.now + TimeDelta::seconds(15), 15);
    assert_eq!(asks(&out).len(), 1);
    assert_eq!(w.start_runs(), 1);
}

#[test]
fn skill_back_to_draft_closes_prompt_and_pauses_until_ready_again() {
    let mut w = daily_world(due() - min(1));
    let p = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;
    w.ready.clear();
    let out = w.run_until(w.now + TimeDelta::seconds(15), 15);
    assert_eq!(closes(&out), vec![(p, CloseReason::Invalidated)]);
    let rec = &records(&out)[0];
    assert_eq!((rec.event, rec.reason), (Event::Skipped, Some(SkipReason::SkillNotReady)));
    assert_eq!(w.run_now(p), Err(Invalid));

    let next_due = due() + min(24 * 60);
    let out = w.run_until(next_due + min(10), 60);
    assert!(out.is_empty());

    w.ready.insert("a".into());
    let out = w.run_until(next_due + min(24 * 60), 60);
    assert_eq!(asks(&out).len(), 1);
    assert_eq!(asks(&out)[0].1, due_key("s1", next_due + min(24 * 60)));
}

#[test]
fn paused_period_is_not_caught_up_when_skill_becomes_ready() {
    let mut w = daily_world(due() - min(30));
    w.ready.clear();
    w.run_until(due() + min(10), 60);
    w.ready.insert("a".into());
    let out = w.run_until(due() + min(20), 60);
    assert!(out.is_empty());
}

#[test]
fn run_now_when_skill_just_became_draft_is_skipped_without_run() {
    let mut w = daily_world(due() - min(1));
    let p = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;
    w.ready.clear();
    let out = w.run_now(p).unwrap();
    let rec = &records(&out)[0];
    assert_eq!((rec.event, rec.reason), (Event::Skipped, Some(SkipReason::SkillNotReady)));
    assert_eq!(w.start_runs(), 0);
    assert_eq!(w.m.state_of(&due_key("s1", due())), None);
}

#[test]
fn deleting_schedule_or_disabling_it_closes_open_prompt_as_invalidated() {
    let mut w = daily_world(due() - min(1));
    let p = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;
    w.scheds.clear();
    let out = w.run_until(w.now + TimeDelta::seconds(15), 15);
    assert_eq!(closes(&out), vec![(p, CloseReason::Invalidated)]);
    assert_eq!(w.run_now(p), Err(Invalid));
    assert_eq!(w.start_runs(), 0);

    let mut w = daily_world(due() - min(1));
    let p = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;
    w.scheds[0].enabled = false;
    let out = w.run_until(w.now + TimeDelta::seconds(15), 15);
    assert_eq!(closes(&out), vec![(p, CloseReason::Invalidated)]);
}

#[test]
fn new_due_supersedes_older_unfinished_occurrence() {
    let mut w = World::new(vn(), vec![sched("s5", "a", "*/5 * * * *")], utc(2026, 11, 30, 1, 0, 7));
    let first = asks(&w.run_until(utc(2026, 11, 30, 1, 5, 15), 15))[0].clone();
    w.idle = TimeDelta::zero();
    let out = w.run_until(utc(2026, 11, 30, 1, 10, 15), 15);
    let second = asks(&out);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].1, due_key("s5", utc(2026, 11, 30, 1, 10, 0)));
    let evs = events(&out);
    assert!(evs.contains(&Event::Missed) && evs.contains(&Event::Asking));
    assert_eq!(w.m.state_of(&first.1), None);
    assert_eq!(w.run_now(first.0), Err(Invalid));
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn superseding_closes_the_open_prompt_with_superseded() {
    let config = Config { ask_timeout: min(30), ..cfg() };
    let mut w = World::with_config(vn(), vec![sched("s5", "a", "*/5 * * * *")], utc(2026, 11, 30, 1, 0, 7), config);
    let first = asks(&w.run_until(utc(2026, 11, 30, 1, 5, 15), 15))[0].clone();
    let out = w.run_until(utc(2026, 11, 30, 1, 10, 15), 15);
    assert_eq!(closes(&out), vec![(first.0, CloseReason::Superseded)]);
    assert_eq!(asks(&out).len(), 1);
    assert_eq!(w.run_now(first.0), Err(Invalid));
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn every_5_min_with_10_min_postpone_old_is_missed_and_only_one_prompt_for_new() {
    let mut w = World::new(vn(), vec![sched("s5", "a", "*/5 * * * *")], utc(2026, 11, 30, 1, 0, 7));
    let first = asks(&w.run_until(utc(2026, 11, 30, 1, 5, 15), 15))[0].clone();
    w.postpone(first.0, 10);

    let out = w.run_until(utc(2026, 11, 30, 1, 5, 15) + min(5), 15);
    let a = asks(&out);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].1, due_key("s5", utc(2026, 11, 30, 1, 10, 0)));
    let missed: Vec<_> = records(&out).into_iter().filter(|r| r.event == Event::Missed).map(|r| r.due).collect();
    assert_eq!(missed, vec!["2026-11-30T08:05:00+07:00".to_string()]);
    assert_eq!(w.m.state_of(&first.1), None);

    let later = w.run_until(utc(2026, 11, 30, 1, 5, 15) + min(10), 15);
    assert!(!asks(&later).iter().any(|k| k.1 == first.1));
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn restart_after_run_started_does_not_ask_again_and_unsettled_ask_is_reasked() {
    let tmp = Tmp::new();
    let store = Store::open(&tmp.0);
    let mut w = daily_world(due() - min(1));
    let p = asks(&w.run_until(due() + TimeDelta::seconds(15), 15))[0].0;
    w.run_now(p).unwrap();
    for o in &w.log {
        if let Output::History(r) = o {
            append_history(&store, r).unwrap();
        }
    }
    let hist = load_history(&store).unwrap();
    assert_eq!(hist.iter().map(|r| r.event).collect::<Vec<_>>(), vec![Event::Asking, Event::RunStarted]);
    assert_eq!(hist[1].due, "2026-11-30T08:00:00+07:00");

    let mut b = World::restored(vn(), vec![sched("s1", "a", DAILY_8)], due() + min(2), &hist);
    assert!(b.run_until(due() + min(30), 15).is_empty());

    let c = World::restored(vn(), vec![sched("s1", "a", DAILY_8)], due() + min(2), &hist[..1]);
    assert_eq!(asks(&c.log).len(), 1);
    assert_eq!(asks(&c.log)[0].1, due_key("s1", due()));
}

fn history_at(due: &str, event: Event) -> Record {
    Record {
        schedule: "s1".into(),
        due: due.into(),
        event,
        minutes: None,
        reason: None,
        run: None,
        status: None,
        at: due.into(),
    }
}

#[test]
fn restart_after_three_days_asks_nearest_only_and_marks_older_missed() {
    let history = [history_at("2026-11-27T08:00:00+07:00", Event::RunStarted)];
    let mut w = World::build(vn(), vec![sched("s1", "a", DAILY_8)], utc(2026, 11, 30, 1, 0, 10), cfg(), &history);
    let out = w.tick();
    assert_eq!(events(&out), vec![Event::Missed, Event::Missed, Event::Asking]);
    let missed: Vec<_> = records(&out).into_iter().filter(|r| r.event == Event::Missed).map(|r| r.due).collect();
    assert_eq!(missed, vec!["2026-11-28T08:00:00+07:00".to_string(), "2026-11-29T08:00:00+07:00".to_string()]);
    assert_eq!(asks(&out).len(), 1);
    assert_eq!(asks(&out)[0].1, due_key("s1", due()));
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn restart_with_only_run_finished_recorded_does_not_ask_that_due_again() {
    let history = [history_at("2026-11-30T08:00:00+07:00", Event::RunFinished)];
    let mut w = World::build(vn(), vec![sched("s1", "a", DAILY_8)], utc(2026, 11, 30, 1, 10, 0), cfg(), &history);
    assert!(asks(&w.run_until(w.now + min(30), 15)).is_empty());
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn restart_after_three_days_beyond_window_records_all_missed_and_asks_nothing() {
    let history = [history_at("2026-11-27T08:00:00+07:00", Event::Missed)];
    let mut w = World::build(vn(), vec![sched("s1", "a", DAILY_8)], utc(2026, 11, 30, 4, 0, 0), cfg(), &history);
    let out = w.tick();
    assert_eq!(events(&out), vec![Event::Missed, Event::Missed, Event::Missed]);
    assert!(asks(&out).is_empty());
    assert!(w.run_until(w.now + min(60), 60).is_empty());
}

#[test]
fn restart_when_locked_waits_for_unlock() {
    let history = [history_at("2026-11-29T08:00:00+07:00", Event::RunStarted)];
    let mut w = World::build(vn(), vec![sched("s1", "a", DAILY_8)], utc(2026, 11, 30, 1, 30, 0), cfg(), &history);
    w.locked = true;
    let out = w.tick();
    assert_eq!(events(&out), vec![Event::WaitingUnlock]);
    w.locked = false;
    assert_eq!(asks(&w.run_until(w.now + TimeDelta::seconds(15), 15)).len(), 1);
}

#[test]
fn sleep_across_due_wakes_within_window_asks_and_beyond_window_is_missed() {
    let mut w = daily_world(utc(2026, 11, 29, 23, 0, 0));
    w.now = utc(2026, 11, 30, 2, 0, 0);
    let out = w.tick();
    assert_eq!(asks(&out).len(), 1);
    assert_eq!(events(&out), vec![Event::Asking]);

    let mut w = daily_world(utc(2026, 11, 29, 23, 0, 0));
    w.now = utc(2026, 11, 30, 4, 0, 0);
    let out = w.tick();
    assert!(asks(&out).is_empty());
    assert_eq!(events(&out), vec![Event::Missed]);
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn sleep_for_days_only_nearest_due_is_asked_and_older_are_missed() {
    let mut w = daily_world(utc(2026, 11, 29, 23, 0, 0));
    w.now = utc(2026, 12, 3, 2, 0, 0);
    let out = w.tick();
    assert_eq!(events(&out), vec![Event::Missed, Event::Missed, Event::Missed, Event::Asking]);
    assert_eq!(asks(&out)[0].1, due_key("s1", utc(2026, 12, 3, 1, 0, 0)));
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn many_missed_dues_are_capped() {
    let mut w = World::new(vn(), vec![sched("s1", "a", "* * * * *")], utc(2026, 11, 30, 1, 0, 0));
    w.now = utc(2026, 12, 3, 1, 0, 0);
    let out = w.tick();
    assert!(events(&out).len() <= 52);
    assert_eq!(asks(&out).len(), 1);
}

#[test]
fn clock_back_one_hour_then_forward_three_hours_never_duplicates_a_due() {
    let mut w = World::new(vn(), vec![sched("s30", "a", "*/30 * * * *")], utc(2026, 11, 30, 1, 0, 7));
    w.idle = TimeDelta::zero();
    w.run_until(utc(2026, 11, 30, 1, 30, 30), 15);

    w.now = utc(2026, 11, 30, 0, 30, 7);
    let mut after_back = w.tick();
    after_back.extend(w.run_until(utc(2026, 11, 30, 1, 29, 0), 15));
    assert!(asks(&after_back).is_empty(), "{after_back:?}");
    assert!(events(&after_back).is_empty());

    w.now = utc(2026, 11, 30, 3, 30, 7);
    let out = w.tick();
    let missed = events(&out).iter().filter(|e| **e == Event::Missed).count();
    assert!(missed >= 3, "older dues are only recorded missed: {missed}");
    let a = asks(&out);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].1, due_key("s30", utc(2026, 11, 30, 3, 30, 0)));
    assert_eq!(w.start_runs(), 0);

    let keys: Vec<_> = asks(&w.log).into_iter().map(|a| a.1).collect();
    let unique: HashSet<_> = keys.iter().cloned().collect();
    assert_eq!(unique.len(), keys.len(), "một Occurrence mỗi (schedule, due): {keys:?}");
}

#[test]
fn clock_jump_back_does_not_refire_dues_already_handled() {
    let mut w = daily_world(due() - min(1));
    w.idle = TimeDelta::zero();
    assert_eq!(asks(&w.run_until(due() + TimeDelta::seconds(15), 15)).len(), 1);
    w.now = due() - min(60);
    w.tick();
    let out = w.run_until(due() + min(1), 15);
    assert!(asks(&out).is_empty());
}

#[derive(Clone, Copy, Debug)]
struct ZoneOffset(FixedOffset);

impl Offset for ZoneOffset {
    fn fix(&self) -> FixedOffset {
        self.0
    }
}

impl fmt::Display for ZoneOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone, Copy, Debug)]
struct UsEastern;

fn est() -> ZoneOffset {
    ZoneOffset(FixedOffset::west_opt(5 * 3600).unwrap())
}

fn edt() -> ZoneOffset {
    ZoneOffset(FixedOffset::west_opt(4 * 3600).unwrap())
}

impl UsEastern {
    fn offset_at_utc(utc: &NaiveDateTime) -> ZoneOffset {
        let spring = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap().and_hms_opt(7, 0, 0).unwrap();
        let fall = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap().and_hms_opt(6, 0, 0).unwrap();
        if *utc >= spring && *utc < fall { edt() } else { est() }
    }
}

impl TimeZone for UsEastern {
    type Offset = ZoneOffset;

    fn from_offset(_: &ZoneOffset) -> UsEastern {
        UsEastern
    }

    fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<ZoneOffset> {
        self.offset_from_local_datetime(&local.and_hms_opt(12, 0, 0).unwrap())
    }

    fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<ZoneOffset> {
        let valid = |o: ZoneOffset| {
            let as_utc = *local - TimeDelta::seconds(o.0.local_minus_utc().into());
            Self::offset_at_utc(&as_utc).0 == o.0
        };
        match (valid(edt()), valid(est())) {
            (true, true) => LocalResult::Ambiguous(edt(), est()),
            (true, false) => LocalResult::Single(edt()),
            (false, true) => LocalResult::Single(est()),
            (false, false) => LocalResult::None,
        }
    }

    fn offset_from_utc_date(&self, utc: &NaiveDate) -> ZoneOffset {
        Self::offset_at_utc(&utc.and_hms_opt(12, 0, 0).unwrap())
    }

    fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> ZoneOffset {
        Self::offset_at_utc(utc)
    }
}

fn one_ask_per_local_day(when: &str, from: DateTime<Utc>, to: DateTime<Utc>, expected_days: u32) {
    let mut w = World::new(UsEastern, vec![sched("dst", "a", when)], from);
    w.idle = TimeDelta::zero();
    w.run_until(to, 300);
    let dues: Vec<_> = asks(&w.log).into_iter().map(|a| a.1.due).collect();
    let unique: HashSet<_> = dues.iter().cloned().collect();
    assert_eq!(unique.len(), dues.len(), "{dues:?}");
    let days: Vec<_> = dues.iter().map(|d| d.with_timezone(&UsEastern).date_naive()).collect();
    let unique_days: HashSet<_> = days.iter().cloned().collect();
    assert_eq!(unique_days.len(), days.len(), "mỗi ngày địa phương đúng một lần: {days:?}");
    assert_eq!(days.len() as u32, expected_days);
    assert_eq!(w.start_runs(), 0);
}

#[test]
fn dst_spring_forward_fires_once_per_local_day() {
    one_ask_per_local_day("30 2 * * *", utc(2026, 3, 7, 12, 0, 0), utc(2026, 3, 10, 12, 0, 0), 3);
}

#[test]
fn dst_fall_back_fires_once_per_local_day() {
    one_ask_per_local_day("30 1 * * *", utc(2026, 10, 31, 12, 0, 0), utc(2026, 11, 3, 12, 0, 0), 3);
}

#[test]
fn dst_next_due_follows_local_wall_clock() {
    let s = sched("dst", "a", "0 9 * * *");
    let before = utc(2026, 3, 7, 15, 0, 0).with_timezone(&UsEastern);
    let first = s.next_due(&before).unwrap();
    assert_eq!(first.with_timezone(&Utc), utc(2026, 3, 8, 13, 0, 0));
    let second = s.next_due(&first).unwrap();
    assert_eq!(second.with_timezone(&Utc), utc(2026, 3, 9, 13, 0, 0));
    let preview = s.preview(&before, 3).into_iter().map(|d| d.with_timezone(&Utc)).collect::<Vec<_>>();
    assert_eq!(preview, vec![first.with_timezone(&Utc), second.with_timezone(&Utc), utc(2026, 3, 10, 13, 0, 0)]);
}

#[test]
fn next_due_and_preview_use_five_field_local_cron() {
    let s = sched("w", "a", "0 8 * * MON");
    let thu = vn().with_ymd_and_hms(2026, 11, 26, 12, 0, 0).unwrap();
    let next = s.next_due(&thu).unwrap();
    assert_eq!(next, vn().with_ymd_and_hms(2026, 11, 30, 8, 0, 0).unwrap());
    let p = s.preview(&thu, 3);
    assert_eq!(
        p,
        vec![
            vn().with_ymd_and_hms(2026, 11, 30, 8, 0, 0).unwrap(),
            vn().with_ymd_and_hms(2026, 12, 7, 8, 0, 0).unwrap(),
            vn().with_ymd_and_hms(2026, 12, 14, 8, 0, 0).unwrap(),
        ]
    );
    assert_eq!(next.to_rfc3339(), "2026-11-30T08:00:00+07:00");
    assert_eq!(s.next_due(&next).unwrap(), p[1]);
    assert_eq!(preview_cron("*/15 * * * *", &thu, 2).unwrap().len(), 2);
    assert!(preview_cron("0 0 8 * * *", &thu, 2).is_err());
    assert!(preview_cron("61 8 * * *", &thu, 2).is_err());
    assert!(sched("x", "a", "nonsense").next_due(&thu).is_none());
}

const SKILL: &str = "version: 1\nname: xuat-bao-cao\ninputs:\n  - name: tuan\nsteps:\n  - id: 1\n    intent: wait\n    action: wait\n    wait_ms: 10\n";

fn store_with_skill() -> (Tmp, Store) {
    let tmp = Tmp::new();
    let store = Store::open(&tmp.0);
    store.create_skill("xuat-bao-cao", &Skill::from_yaml(SKILL).unwrap()).unwrap();
    (tmp, store)
}

fn entry(id: &str, skill: &str, inputs: &str, extra: &str) -> String {
    format!("  - id: {id}\n    skill: {skill}\n    inputs: {inputs}\n    when: \"0 8 * * MON\"\n{extra}")
}

#[test]
fn load_without_file_is_empty() {
    let (_t, store) = store_with_skill();
    let l = load_schedules(&store).unwrap();
    assert!(l.schedules.is_empty() && l.rejected.is_empty());
}

#[test]
fn load_excludes_and_reports_each_invalid_entry_but_keeps_valid_ones() {
    let (_t, store) = store_with_skill();
    let good_inputs = "{tuan: \"2026-W48\"}";
    let mut y = String::from("version: 1\nschedules:\n");
    y += &entry("ok", "xuat-bao-cao", good_inputs, "");
    y += &entry("unk", "xuat-bao-cao", good_inputs, "    colour: red\n");
    y += &entry("noskill", "khong-co", good_inputs, "");
    y += &entry("noinput", "xuat-bao-cao", "{}", "");
    y += &entry("ok", "xuat-bao-cao", good_inputs, "");
    y += &entry("zero", "xuat-bao-cao", good_inputs, "    wait_window_minutes: 0\n");
    y += &entry("extra", "xuat-bao-cao", "{tuan: a, khac: b}", "");
    y += "  - id: badcron\n    skill: xuat-bao-cao\n    inputs: {tuan: a}\n    when: \"61 8 * * *\"\n";
    y += "  - id: sixfields\n    skill: xuat-bao-cao\n    inputs: {tuan: a}\n    when: \"0 0 8 * * *\"\n";
    y += "  - id: nowhen\n    skill: xuat-bao-cao\n    inputs: {tuan: a}\n";
    fs::write(store.schedules_path(), y).unwrap();

    let l = load_schedules(&store).unwrap();
    assert_eq!(l.schedules.len(), 1);
    assert_eq!(l.schedules[0].id, "ok");
    assert_eq!((l.schedules[0].wait_window_minutes, l.schedules[0].enabled), (120, true));

    let got: Vec<_> = l
        .rejected
        .iter()
        .map(|r| (r.index, r.errors.iter().map(|e| (e.field.as_str(), e.code)).collect::<Vec<_>>()))
        .collect();
    assert_eq!(
        got,
        vec![
            (1, vec![("colour", "unknown_field")]),
            (2, vec![("skill", "unknown_skill")]),
            (3, vec![("inputs.tuan", "missing_input")]),
            (4, vec![("id", "duplicate")]),
            (5, vec![("wait_window_minutes", "out_of_range")]),
            (6, vec![("inputs.khac", "unknown_input")]),
            (7, vec![("when", "invalid_cron")]),
            (8, vec![("when", "invalid_cron")]),
            (9, vec![("when", "required")]),
        ]
    );
    assert_eq!(l.rejected[0].id.as_deref(), Some("unk"));
}

#[test]
fn load_rejects_file_level_corruption() {
    let (_t, store) = store_with_skill();
    for y in [
        "version: 2\nschedules: []\n",
        "version: 1\nschedules: []\nextra: 1\n",
        "version: 1\nschedules: [\n",
        "schedules: []\n",
    ] {
        fs::write(store.schedules_path(), y).unwrap();
        assert!(load_schedules(&store).is_err(), "{y}");
    }
}

#[test]
fn save_then_load_round_trips() {
    let (_t, store) = store_with_skill();
    let mut s = sched("s-7f3a", "xuat-bao-cao", "0 8 * * MON");
    s.inputs.insert("tuan".into(), "2026-W48".into());
    s.wait_window_minutes = 90;
    s.enabled = false;
    save_schedules(&store, std::slice::from_ref(&s)).unwrap();
    let l = load_schedules(&store).unwrap();
    assert_eq!(l.schedules, vec![s]);
    assert!(l.rejected.is_empty());
}

#[test]
fn history_round_trip_skips_torn_last_line() {
    let (_t, store) = store_with_skill();
    let r = history_at("2026-11-30T08:00:00+07:00", Event::Postponed);
    append_history(&store, &Record { minutes: Some(15), ..r.clone() }).unwrap();
    let mut text = fs::read_to_string(store.schedule_history_path()).unwrap();
    text.push_str("{\"schedule\":\"s1\",\"du");
    fs::write(store.schedule_history_path(), text).unwrap();
    let h = load_history(&store).unwrap();
    assert_eq!(h.len(), 1);
    assert_eq!(h[0].minutes, Some(15));
    let line = fs::read_to_string(store.schedule_history_path()).unwrap();
    assert!(line.starts_with(
        "{\"schedule\":\"s1\",\"due\":\"2026-11-30T08:00:00+07:00\",\"event\":\"postponed\",\"minutes\":15,"
    ));
}

#[test]
fn schedule_validate_reports_codes_for_save_path() {
    let skill = Skill::from_yaml(SKILL).unwrap();
    let mut s = sched("bad id!", "xuat-bao-cao", "0 8 * * *");
    let codes: Vec<_> = s.validate(Some(&skill)).into_iter().map(|e| (e.field, e.code)).collect();
    assert_eq!(codes, vec![("id".to_string(), "invalid_id"), ("inputs.tuan".to_string(), "missing_input")]);
    s.id = "ok".into();
    assert_eq!(s.validate(None).len(), 1);
}

#[test]
fn zero_start_run_without_run_now_across_mixed_scenario() {
    let mut w =
        World::new(vn(), vec![sched("s5", "a", "*/5 * * * *"), sched("d", "b", DAILY_8)], utc(2026, 11, 30, 0, 0, 7));
    for step in 0..12 {
        w.locked = step % 4 == 1;
        w.run_active = step % 5 == 2;
        w.idle = if step % 3 == 0 { TimeDelta::zero() } else { min(10) };
        w.run_until(w.now + min(20), 15);
    }
    assert!(!asks(&w.log).is_empty());
    assert_eq!(w.start_runs(), 0);
}
