//! The one Event API cursor (Syncshell `internal/session/events.go`): a
//! filtered long-poll (1 s) that re-hydrates on configuration and state
//! events or a cursor gap, feeds the activity rotation, and runs the
//! scheduled full refresh, lifecycle probe and activity rotation. Errors
//! mark the snapshot stale (an unverified listener takes it offline) and
//! back off (250 ms doubling to 8 s, plus a fixed jitter) without delaying
//! a scheduled refresh or probe.

use std::thread;
use std::time::{Duration, Instant};

use super::activity::ACTIVITY_CYCLE;
#[cfg(test)]
use super::client::Code;
use super::client::{self, Event};
use super::session::Session;
use super::types::Published;

const EVENT_POLL_SECONDS: u64 = 1;

pub const EVENT_TYPES: [&str; 18] = [
    "ConfigSaved",
    "DeviceConnected",
    "DeviceDisconnected",
    "DownloadProgress",
    "FolderErrors",
    "FolderPaused",
    "FolderResumed",
    "FolderScanProgress",
    "FolderSummary",
    "ItemFinished",
    "ItemStarted",
    "LocalIndexUpdated",
    "PendingDevicesChanged",
    "PendingFoldersChanged",
    "DeviceDiscovered",
    "RemoteDownloadProgress",
    "StateChanged",
    "StartupComplete",
];

/// Runs forever, handing every changed snapshot to `emit`.
pub fn run(session: &Session, emit: &dyn Fn(Published)) {
    let mut poll = Poll::start(session, emit);
    loop {
        poll.next(session, emit);
    }
}

/// The event cursor and what the loop owes the session.
struct Poll {
    cursor: i64,
    /// Failed polls in a row.
    retry: u32,
    schedule: Schedule,
}

impl Poll {
    fn start(session: &Session, emit: &dyn Fn(Published)) -> Poll {
        let (cursor, retry) = match session.client.events(0, 1, 0, &EVENT_TYPES) {
            Ok(events) => (events.last().map_or(0, |e| e.id), 0u32),
            Err(error) => {
                report_failure(session, emit, &error);
                (0, 1)
            }
        };
        Poll {
            cursor,
            retry,
            schedule: Schedule {
                refresh: Instant::now() + session.refresh_interval(),
                lifecycle: Instant::now() + session.probe_interval(),
                activity: Instant::now() + ACTIVITY_CYCLE,
            },
        }
    }

    /// One poll, and the work it calls for.
    fn next(&mut self, session: &Session, emit: &dyn Fn(Published)) {
        let schedule = &mut self.schedule;
        let (since, limit) = if self.retry > 0 {
            (0, 1)
        } else {
            (self.cursor, 256)
        };
        let events = match session
            .client
            .events(since, limit, EVENT_POLL_SECONDS, &EVENT_TYPES)
        {
            Ok(events) => events,
            Err(error) => {
                report_failure(session, emit, &error);
                let now = Instant::now();
                let mut delay = retry_delay(self.retry);
                for deadline in [schedule.refresh, schedule.lifecycle, schedule.activity] {
                    delay = delay.min(deadline.saturating_duration_since(now));
                }
                thread::sleep(delay);
                self.retry += 1;
                schedule.reconcile(session, emit, Instant::now());
                return;
            }
        };
        if self.retry > 0 {
            // Keep unread activity when the old sequence survived a restart.
            if events.last().is_none_or(|e| e.id < self.cursor) {
                self.cursor = 0;
            }
            emit_latest(emit, session.refresh().0);
            schedule.refreshed(session, Instant::now());
            self.retry = 0;
            return;
        }
        // A good poll after a failed check (here or in a refresh) refreshes.
        let mut hydrate = session.current().shows_unverified();
        if !events.is_empty() {
            hydrate |= discontinuity(self.cursor, &events) || requires_hydration(&events);
            self.cursor = events.last().map_or(self.cursor, |e| e.id);
        }
        if hydrate {
            emit_latest(emit, session.refresh().0);
            schedule.refreshed(session, Instant::now());
        }
        if !events.is_empty() && session.process_activity_events(&events, Instant::now()) {
            emit_latest(emit, session.publish_activity(false, Instant::now()));
        }
        schedule.reconcile(session, emit, Instant::now());
    }
}

struct Schedule {
    refresh: Instant,
    lifecycle: Instant,
    activity: Instant,
}

impl Schedule {
    fn refreshed(&mut self, session: &Session, now: Instant) {
        self.refresh = now + session.refresh_interval();
        self.lifecycle = now + session.probe_interval();
    }

    fn reconcile(&mut self, session: &Session, emit: &dyn Fn(Published), now: Instant) {
        if session.take_config_changed() {
            self.refresh = now;
            self.lifecycle = now;
        }
        if now >= self.activity {
            emit_latest(emit, session.publish_activity(true, now));
            self.activity = now + ACTIVITY_CYCLE;
        }
        if now >= self.refresh {
            emit_latest(emit, session.refresh().0);
            self.refreshed(session, now);
        } else if now >= self.lifecycle {
            emit_latest(emit, session.refresh_lifecycle());
            self.lifecycle = now + session.probe_interval();
        }
    }
}

/// A failed event request leaves the snapshot stale; the published state
/// follows the newest observation. A failed listener check is shown from
/// this request (the transport retired the connections proven earlier), and
/// a failure of another kind replaces one shown; both are emitted before
/// the refresh, which may wait for a lifecycle action. A repeat of what is
/// shown changes nothing (no lifecycle probe). The next good poll refreshes.
fn report_failure(session: &Session, emit: &dyn Fn(Published), error: &client::Error) {
    let shown = |published| emit_latest(emit, published);
    emit_latest(emit, session.report_failure(error.clone(), &shown));
}

fn emit_latest(emit: &dyn Fn(Published), published: Published) {
    if published.revision != 0 {
        emit(published);
    }
}

/// True when the IDs after `cursor` are not consecutive (Syncthing dropped
/// events or restarted).
pub fn discontinuity(cursor: i64, events: &[Event]) -> bool {
    let mut expected = cursor + 1;
    for (index, event) in events.iter().enumerate() {
        if (cursor != 0 || index > 0) && event.id != expected {
            return true;
        }
        expected = event.id + 1;
    }
    false
}

/// Everything but transfer progress changes the hydrated state.
pub fn requires_hydration(events: &[Event]) -> bool {
    events.iter().any(|e| {
        !matches!(
            e.kind.as_str(),
            "RemoteDownloadProgress" | "DownloadProgress" | "ItemStarted" | "ItemFinished"
        )
    })
}

/// 250 ms × 2^attempt (attempt ≤ 5) plus a fixed 0–100 ms jitter.
pub fn retry_delay(attempt: u32) -> Duration {
    let attempt = attempt.min(5);
    Duration::from_millis(250 * (1 << attempt) + u64::from((attempt * 97 + 53) % 101))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::core::client::tests::{client_for, peer, reply};
    use crate::core::session::Operational;
    use crate::core::systemd::{Binding, Target};

    /// A Syncthing that answers every request, enough for a full refresh.
    fn answer(_: usize, head: &str) -> String {
        let target = head.split(' ').nth(1).unwrap_or("");
        let body = match target {
            "/rest/noauth/health" => r#"{"status":"OK"}"#,
            "/rest/system/status" => r#"{"myID":"X","startTime":"t"}"#,
            "/rest/config/devices" | "/rest/config/folders" => "[]",
            _ if target.starts_with("/rest/events") => "[]",
            _ => "{}",
        };
        reply("200 OK", "", body)
    }

    fn session_for(port: u16) -> Session {
        Session::new(
            client_for(port),
            Target::default(),
            String::new(),
            Binding::default(),
            String::new(),
            Operational {
                probe_interval: Duration::from_secs(15),
                refresh_interval: Duration::from_secs(60),
            },
        )
    }

    fn unverified() -> client::Error {
        client::Error::new(Code::Unverified, "Syncthing endpoint could not be verified")
    }

    fn shown_error(session: &Session) -> Option<String> {
        session
            .current()
            .state
            .connection
            .error
            .map(|error| error.code)
    }

    #[test]
    fn a_lifecycle_action_does_not_hide_a_failed_check() {
        // `publishes`: the action ends with a snapshot of its own (newer
        // than the failure), or without one, as on a timeout.
        for publishes in [false, true] {
            let (port, _) = peer(answer);
            let session = std::sync::Arc::new(session_for(port));
            assert!(session.refresh().0.state.connection.online);
            // A Start or Stop holds the refresh state from its verification on.
            let mut action = session.begin_lifecycle();
            let (sent, emitted) = std::sync::mpsc::channel();
            let reporter = {
                let session = std::sync::Arc::clone(&session);
                thread::spawn(move || {
                    report_failure(
                        &session,
                        &|published| sent.send(published).unwrap(),
                        &unverified(),
                    );
                })
            };
            // Emitted while the action still holds the refresh state; bounded,
            // so a hidden failure fails the test.
            let first = emitted.recv_timeout(Duration::from_secs(10)).unwrap();
            let connection = &first.state.connection;
            assert!(!connection.online, "{connection:?}");
            assert_eq!(
                connection.error.as_ref().map(|error| error.code.as_str()),
                Some("unverified")
            );
            if publishes {
                let deadline = Instant::now() + Duration::from_secs(10);
                assert!(session.verify_lifecycle(&mut action, deadline).is_some());
            }
            drop(action);
            reporter.join().unwrap();
            let expected = if publishes { None } else { Some("unverified") };
            assert_eq!(shown_error(&session).as_deref(), expected, "{publishes}");
        }
    }

    #[test]
    fn an_action_that_publishes_during_a_report_keeps_its_state() {
        let (port, _) = peer(answer);
        let session = session_for(port);
        assert!(session.refresh().0.state.connection.online);
        // Between the report's read of the action count and its lock, a
        // lifecycle verification publishes a newer state.
        *session.during_report.lock().unwrap() = Some(Box::new(|session: &Session| {
            let mut action = session.begin_lifecycle();
            let deadline = Instant::now() + Duration::from_secs(10);
            assert!(session.verify_lifecycle(&mut action, deadline).is_some());
        }));
        let shown = Mutex::new(Vec::new());
        report_failure(
            &session,
            &|published| shown.lock().unwrap().push(published),
            &unverified(),
        );
        assert!(session.during_report.lock().unwrap().is_none());
        assert_eq!(shown_error(&session), None);
        assert!(session.current().state.connection.online);
        let shown = shown.into_inner().unwrap();
        assert!(
            shown
                .iter()
                .all(|published| published.state.connection.online),
            "{shown:?}"
        );
    }

    #[test]
    fn a_refresh_that_began_before_a_failure_does_not_publish_its_state() {
        // The peer holds the first request after `holding` is set.
        let holding = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (arrived, arrival) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let (arrived, gate) = (Mutex::new(arrived), Mutex::new(gate));
        let held = std::sync::Arc::clone(&holding);
        let (port, _) = peer(move |n, head| {
            if held.swap(false, std::sync::atomic::Ordering::SeqCst) {
                arrived.lock().unwrap().send(()).unwrap();
                gate.lock().unwrap().recv().unwrap();
            }
            answer(n, head)
        });
        let session = std::sync::Arc::new(session_for(port));
        assert!(session.refresh().0.state.connection.online);
        holding.store(true, std::sync::atomic::Ordering::SeqCst);
        let refresher = {
            let session = std::sync::Arc::clone(&session);
            thread::spawn(move || session.refresh().0)
        };
        arrival.recv().unwrap();
        // A poll fails while the refresh waits for its answer.
        let reporter = {
            let session = std::sync::Arc::clone(&session);
            thread::spawn(move || report_failure(&session, &|_| {}, &unverified()))
        };
        let until = Instant::now() + Duration::from_secs(10);
        while shown_error(&session).is_none() && Instant::now() < until {
            thread::park_timeout(Duration::from_millis(5));
        }
        assert_eq!(shown_error(&session).as_deref(), Some("unverified"));
        release.send(()).unwrap();
        let published = refresher.join().unwrap();
        let connection = &published.state.connection;
        assert!(!connection.online, "{connection:?}");
        reporter.join().unwrap();
        assert_eq!(shown_error(&session).as_deref(), Some("unverified"));
    }

    /// A poll with nothing scheduled soon.
    fn poll() -> Poll {
        let later = Instant::now() + Duration::from_secs(3600);
        Poll {
            cursor: 0,
            retry: 0,
            schedule: Schedule {
                refresh: later,
                lifecycle: later,
                activity: later,
            },
        }
    }

    #[test]
    fn a_good_poll_after_a_failed_check_refreshes() {
        let (port, _) = peer(answer);
        let session = session_for(port);
        assert!(session.refresh().0.state.connection.online);
        // A refresh met a listener that failed the check while the event
        // loop's polls kept passing.
        session.report_failure(unverified(), &|_| {});
        assert_eq!(shown_error(&session).as_deref(), Some("unverified"));
        poll().next(&session, &|_| {});
        assert_eq!(shown_error(&session), None);
        assert!(session.current().state.connection.online);
    }

    #[test]
    fn a_failure_of_another_kind_replaces_a_failed_check() {
        let (port, _) = peer(answer);
        let session = session_for(port);
        assert!(session.refresh().0.state.connection.online);
        report_failure(&session, &|_| {}, &unverified());
        let gone = client::Error::new(Code::Disconnected, "could not connect to Syncthing");
        report_failure(&session, &|_| {}, &gone);
        assert_eq!(shown_error(&session).as_deref(), Some("connection"));
        // Then a failed check is shown again.
        report_failure(&session, &|_| {}, &unverified());
        assert_eq!(shown_error(&session).as_deref(), Some("unverified"));
    }

    #[test]
    fn a_second_failed_check_leaves_an_intervening_refresh_offline() {
        let (port, _) = peer(answer);
        let session = session_for(port);
        assert!(session.refresh().0.state.connection.online);
        report_failure(&session, &|_| {}, &unverified());
        assert_eq!(shown_error(&session).as_deref(), Some("unverified"));
        // A successful refresh publishes before the new failure locks the state.
        *session.during_report.lock().unwrap() = Some(Box::new(|session| {
            assert!(session.refresh().0.state.connection.online);
        }));
        report_failure(&session, &|_| {}, &unverified());
        assert!(session.during_report.lock().unwrap().is_none());
        assert_eq!(shown_error(&session).as_deref(), Some("unverified"));
        assert!(!session.current().state.connection.online);
    }

    #[test]
    fn a_repeated_failed_check_does_no_refresh_work() {
        let (port, _) = peer(answer);
        let session = std::sync::Arc::new(session_for(port));
        assert!(session.refresh().0.state.connection.online);
        report_failure(&session, &|_| {}, &unverified());
        // While an action holds the refresh state, a repeat neither waits
        // for it nor probes the lifecycle: it only marks the state stale.
        let action = session.begin_lifecycle();
        let (done, finished) = std::sync::mpsc::channel();
        let reporter = {
            let session = std::sync::Arc::clone(&session);
            thread::spawn(move || {
                report_failure(&session, &|_| {}, &unverified());
                done.send(()).unwrap();
            })
        };
        let result = finished.recv_timeout(Duration::from_secs(10));
        drop(action);
        reporter.join().unwrap();
        assert_eq!(result, Ok(()));
        assert_eq!(shown_error(&session).as_deref(), Some("unverified"));
    }

    #[test]
    fn an_unverified_event_request_is_shown_from_that_request() {
        let (port, heads) = peer(answer);
        let session = session_for(port);
        let (online, error) = session.refresh();
        assert_eq!(error, None);
        assert!(online.state.connection.online);
        let asked = heads.lock().unwrap().len();
        // The event request found a listener that fails the check; a refresh
        // over a connection proven earlier would still pass.
        let shown = Mutex::new(Vec::new());
        let unverified =
            client::Error::new(Code::Unverified, "Syncthing endpoint could not be verified");
        report_failure(
            &session,
            &|published| shown.lock().unwrap().push(published),
            &unverified,
        );
        // At once, then after the refresh.
        let shown = shown.into_inner().unwrap();
        assert_eq!(shown.len(), 2);
        for published in &shown {
            let connection = &published.state.connection;
            assert!(!connection.online, "{connection:?}");
            assert_eq!(
                connection.error.as_ref().map(|error| error.code.as_str()),
                Some("unverified")
            );
        }
        assert_eq!(heads.lock().unwrap().len(), asked);
        // Shown already: a repeat changes nothing.
        let again = Mutex::new(Vec::new());
        report_failure(
            &session,
            &|published| again.lock().unwrap().push(published),
            &unverified,
        );
        let again = again.into_inner().unwrap();
        assert_eq!(
            again.iter().map(|p| p.revision).collect::<Vec<_>>(),
            [shown[1].revision]
        );
    }

    fn events(ids: &[i64]) -> Vec<Event> {
        ids.iter()
            .map(|&id| Event {
                id,
                kind: "ItemStarted".into(),
                data: None,
            })
            .collect()
    }

    #[test]
    fn gaps_are_detected_after_the_cursor() {
        assert!(!discontinuity(0, &events(&[7, 8, 9])));
        assert!(!discontinuity(6, &events(&[7, 8])));
        assert!(discontinuity(5, &events(&[7])));
        assert!(discontinuity(0, &events(&[7, 9])));
    }

    #[test]
    fn retry_delays_back_off_to_a_bounded_ceiling() {
        // 250 ms doubling to 8 s plus at most 100 ms jitter: never a busy
        // loop against a dead Syncthing, never longer than the ceiling.
        // The bounds of each attempt also make every delay longer than the last.
        for attempt in 0..=5u32 {
            let delay = retry_delay(attempt);
            let floor = Duration::from_millis(250 << attempt);
            assert!(
                delay >= floor && delay <= floor + Duration::from_millis(100),
                "attempt {attempt}: {delay:?}"
            );
        }
        assert_eq!(retry_delay(6), retry_delay(5));
        assert_eq!(retry_delay(u32::MAX), retry_delay(5));
    }

    #[test]
    fn progress_alone_needs_no_hydration() {
        assert!(!requires_hydration(&events(&[1, 2])));
        let mut mixed = events(&[1]);
        mixed.push(Event {
            id: 2,
            kind: "StateChanged".into(),
            data: None,
        });
        assert!(requires_hydration(&mixed));
    }
}
