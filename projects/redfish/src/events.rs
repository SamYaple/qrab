//! The EventService: its resource, the SSE stream with Last-Event-ID and
//! `after` resume cursors, and its gap and drop notices.
use crate::{
    AppState, Failure, LOG, Payload, Resource, SYSTEM, auth::Principal, event_time, link, now_ms,
    now_secs, oem, principal, rfc3339, sessions::same_owner, severity,
};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use manager::pod::{self, VmEvent};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

/// The event streams served at once.
pub const STREAMS: usize = 8;
/// The event streams one account may hold at once, half of [`STREAMS`]: one
/// account's streams leave the other accounts theirs, and a user's browser
/// tabs, each with a stream of its own, fit within the share.
pub const ACCOUNT_STREAMS: usize = STREAMS / 2;

/// The open event streams: at most a limit in all, and [`ACCOUNT_STREAMS`]
/// for any one account, whichever credential opened them.
pub struct Streams {
    limit: usize,
    /// Who opened each open stream.
    open: Mutex<Vec<Principal>>,
}

impl Streams {
    /// At most `limit` streams in all.
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            open: Mutex::default(),
        }
    }

    /// How many more streams may open in all.
    pub fn available(&self) -> usize {
        self.limit.saturating_sub(self.held().len())
    }

    fn held(&self) -> MutexGuard<'_, Vec<Principal>> {
        // Its updates cannot panic halfway, so a poisoned lock is still sound.
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Admit a stream for `who`, until the returned [`Stream`] is dropped.
    fn admit(self: &Arc<Self>, who: &Principal) -> Result<Stream, Failure> {
        let mut open = self.held();
        if open.iter().filter(|held| same_owner(held, who)).count() >= ACCOUNT_STREAMS {
            return Err(Failure::unavailable(
                "Too many event streams are open for this account.",
            ));
        }
        if open.len() >= self.limit {
            return Err(Failure::unavailable("Too many event streams are open."));
        }
        open.push(who.clone());
        Ok(Stream {
            streams: self.clone(),
            who: who.clone(),
        })
    }
}

/// One admitted stream's place among the [`Streams`].
struct Stream {
    streams: Arc<Streams>,
    who: Principal,
}

impl Drop for Stream {
    fn drop(&mut self) {
        let mut open = self.streams.held();
        if let Some(index) = open.iter().position(|held| same_owner(held, &self.who)) {
            open.swap_remove(index);
        }
    }
}

pub(crate) async fn event_service(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let value = json!({
        "@odata.id": "/redfish/v1/EventService",
        "@odata.type": "#EventService.v1_10_0.EventService",
        "Id": "EventService",
        "Name": "Event Service",
        "ServiceEnabled": true,
        "ServerSentEventUri": "/redfish/v1/EventService/SSE",
        "EventFormatTypes": ["Event"],
        "RegistryPrefixes": ["Qrab"],
        "ResourceTypes": ["ComputerSystem"],
        "Severities": ["OK", "Warning", "Critical"],
        "Status": {
            "State": "Enabled",
            "Health": "OK",
        },
    });
    Ok(Resource(value))
}

/// An `Event` envelope around one `EventRecord`.
pub(crate) fn event_envelope(id: String, name: &str, record: Value) -> Value {
    json!({
        "@odata.type": "#Event.v1_10_0.Event",
        "Id": id,
        "Name": name,
        "Events": [record],
    })
}

/// The one `EventRecord` for a QMP event, with the required `MemberId`.
pub(crate) fn qmp_event_record(event: &VmEvent, epoch: Option<&str>, payload: Payload) -> Value {
    json!({
        "MemberId": "0",
        "EventType": "Other",
        "EventId": EventCursor::new(epoch, event.seq).to_string(),
        "EventTimestamp": event_time(event),
        "Severity": severity(&event.event),
        "Message": event.event,
        "MessageId": "Qrab.1.0.QmpEvent",
        "MessageArgs": [event.event],
        "OriginOfCondition": link(SYSTEM),
        "Oem": oem(event, epoch, payload),
    })
}

pub(crate) fn qmp_event(event: &VmEvent, epoch: Option<&str>, payload: Payload) -> Value {
    event_envelope(
        EventCursor::new(epoch, event.seq).to_string(),
        "qrab VM event",
        qmp_event_record(event, epoch, payload),
    )
}

/// The SSE `Event` for a QMP event of numbering `epoch` (the page's
/// [`pod::EventPage::epoch`]), as an admin reads it: a viewer's has its
/// `Oem.Qrab.Data` through [`viewer_data`](crate::viewer_data). Its `Id` and
/// `EventId` are the event's [`EventCursor`], the same value as its SSE `id`.
///
/// ```
/// # let event = manager::pod::VmEvent { seq: 4, received_unix_ms: 0, qemu_time: None,
/// #     event: "STOP".into(), data: serde_json::json!({}), truncated: false };
/// let value = qrab_redfish::event_json(&event, Some("0123456789abcdef"));
/// let record = &value["Events"][0];
/// assert_eq!(record["MemberId"], "0");
/// assert_eq!(record["Oem"]["Qrab"]["Sequence"], 4);
/// assert_eq!(record["Oem"]["Qrab"]["Epoch"], "0123456789abcdef");
/// assert_eq!(record["EventId"], "0123456789abcdef.4");
/// assert_eq!(value["Id"], "0123456789abcdef.4");
/// // Without an epoch: the plain sequence.
/// assert_eq!(qrab_redfish::event_json(&event, None)["Id"], "4");
/// ```
pub fn event_json(event: &VmEvent, epoch: Option<&str>) -> Value {
    qmp_event(event, epoch, Payload::Included)
}

/// A position in the event stream: the last delivered sequence of one manager
/// numbering. Its text form is the SSE `id`, the `Last-Event-ID` and `after=`
/// value and the `Event` `Id`: `<epoch>.<sequence>`, or a plain `<sequence>`
/// when the epoch is unknown.
/// An epoch is 1 to 64 ASCII letters, digits or `-`; the sequence is decimal.
///
/// ```
/// use qrab_redfish::EventCursor;
/// let cursor: EventCursor = "0123456789abcdef.42".parse().unwrap();
/// assert_eq!((cursor.epoch.as_deref(), cursor.seq), (Some("0123456789abcdef"), 42));
/// assert_eq!(cursor.to_string(), "0123456789abcdef.42");
/// let plain: EventCursor = "42".parse().unwrap();
/// assert_eq!((plain.epoch.as_deref(), plain.seq), (None, 42));
/// assert_eq!(plain.to_string(), "42");
/// for bad in ["", "-1", "+1", ".4", "abc.", "abc.-1", "a b.4", "abc.4.5", "x"] {
///     assert!(bad.parse::<EventCursor>().is_err(), "{bad}");
/// }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventCursor {
    pub epoch: Option<String>,
    pub seq: u64,
}

impl EventCursor {
    pub fn new(epoch: Option<&str>, seq: u64) -> Self {
        Self {
            epoch: epoch.map(str::to_owned),
            seq,
        }
    }

    /// The newest position of `page`'s numbering.
    pub fn latest(page: &pod::EventPage) -> Self {
        Self::new(page.epoch.as_deref(), page.latest)
    }

    pub(crate) fn valid_epoch(epoch: &str) -> bool {
        (1..=64).contains(&epoch.len())
            && epoch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }
}

impl std::fmt::Display for EventCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.epoch {
            Some(epoch) => write!(f, "{epoch}.{}", self.seq),
            None => write!(f, "{}", self.seq),
        }
    }
}

impl std::str::FromStr for EventCursor {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, ()> {
        let (epoch, seq) = match value.split_once('.') {
            Some((epoch, seq)) if Self::valid_epoch(epoch) => (Some(epoch), seq),
            Some(_) => return Err(()),
            None => (None, value),
        };
        // `u64::from_str` accepts a leading `+`; a cursor is digits only.
        if seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        Ok(Self::new(epoch, seq.parse().map_err(|_| ())?))
    }
}

/// A stream-only notice: these describe the stream, not a QMP event, so they
/// have no sequence number and are never written to the event log.
pub(crate) fn notice(
    id: String,
    severity: &str,
    message: String,
    message_id: &str,
    args: Vec<String>,
    oem: Value,
) -> Value {
    event_envelope(
        id.clone(),
        "qrab event stream notice",
        json!({
            "MemberId": "0",
            "EventType": "Other",
            "EventId": id,
            "EventTimestamp": rfc3339(now_ms()),
            "Severity": severity,
            "Message": message,
            "MessageId": message_id,
            "MessageArgs": args,
            "OriginOfCondition": link(LOG),
            "Oem": {"Qrab": oem},
        }),
    )
}

/// Why a cursor read cannot continue gaplessly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GapCause {
    /// Events after the cursor were evicted from the bounded history.
    Evicted,
    /// The cursor names an event of an earlier numbering: the manager
    /// restarted and numbers from 1 again (see [`read_after`]).
    SequenceRestarted,
}

/// One gap a reader must be told about before the events that follow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Gap {
    pub cause: GapCause,
    /// The reader's cursor (its last delivered sequence).
    pub after: u64,
    /// Evicted events of the current numbering. The earlier numbering's events
    /// a restarted reader never got are unknown, so its notice reports `null`.
    pub evicted: u64,
    /// The first retained sequence delivered next.
    pub resumes_at: Option<u64>,
}

impl Gap {
    pub fn json(&self) -> Value {
        let missed = match self.cause {
            GapCause::Evicted => Some(self.evicted),
            GapCause::SequenceRestarted => None,
        };
        gap_json(self.cause, self.after, missed, self.resumes_at)
    }
}

/// Read the retained events after `cursor` with `read` (which takes a
/// sequence), the one gap to report before them, if any, and the cursor to
/// continue from.
///
/// The cursor names an earlier manager instance's numbering when its epoch
/// differs from the page's, or, when either epoch is unknown, when its
/// sequence is above the newest one. Every event of the current numbering is
/// then newer than anything that reader received, so the read restarts at 0:
/// nothing retained is skipped and nothing it already saw is replayed. A page
/// without an epoch and without events (a mirror of the manager's events
/// that has not yet synchronized) gives nothing to compare or deliver, so the
/// cursor is kept.
/// A plain cursor not above the newest sequence is taken as current and
/// continues under the page's epoch.
pub(crate) fn read_after(
    cursor: &EventCursor,
    read: impl Fn(u64) -> pod::EventPage,
) -> (pod::EventPage, Option<Gap>, EventCursor) {
    let page = read(cursor.seq);
    let restarted = match (&cursor.epoch, &page.epoch) {
        (Some(ours), Some(theirs)) => ours != theirs,
        (_, None) if page.latest == 0 => false,
        _ => cursor.seq > page.latest,
    };
    if restarted {
        let page = read(0);
        let gap = Gap {
            cause: GapCause::SequenceRestarted,
            after: cursor.seq,
            evicted: page.missed,
            resumes_at: page.events.first().map(|event| event.seq),
        };
        let next = EventCursor::new(page.epoch.as_deref(), page.next);
        return (page, Some(gap), next);
    }
    let gap = (page.missed > 0).then(|| Gap {
        cause: GapCause::Evicted,
        after: cursor.seq,
        evicted: page.missed,
        resumes_at: page.events.first().map(|event| event.seq),
    });
    let next = EventCursor {
        epoch: page.epoch.clone().or_else(|| cursor.epoch.clone()),
        // A cursor of this numbering above a lagging mirror's newest
        // sequence waits there instead of replaying what it already has.
        seq: cursor.seq.max(page.next),
    };
    (page, gap, next)
}

/// The SSE gap record: `missed` QMP events after sequence `after` were evicted
/// from the bounded history before this stream read them; `resumes_at` is the
/// first retained sequence delivered next.
///
/// ```
/// let gap = qrab_redfish::missed_event_json(3, 7, Some(11));
/// let record = &gap["Events"][0];
/// assert_eq!(record["MessageId"], "Qrab.1.0.EventsMissed");
/// assert_eq!(record["MessageArgs"], serde_json::json!(["7", "3"]));
/// assert_eq!(record["Oem"]["Qrab"]["MissedEvents"], 7);
/// assert_eq!(record["Oem"]["Qrab"]["Reason"], "Evicted");
/// assert_eq!(record["Oem"]["Qrab"]["OldestAvailableSequence"], 11);
/// ```
pub fn missed_event_json(after: u64, missed: u64, resumes_at: Option<u64>) -> Value {
    gap_json(GapCause::Evicted, after, Some(missed), resumes_at)
}

/// The gap record for a cursor from an earlier manager numbering: how many
/// events after `after` the reader missed is unknown (`MissedEvents: null`);
/// delivery resumes at the oldest retained event of the current numbering.
///
/// ```
/// let gap = qrab_redfish::sequence_restarted_event_json(500, Some(1));
/// let record = &gap["Events"][0];
/// assert_eq!(record["MessageId"], "Qrab.1.0.EventsMissed");
/// assert_eq!(record["MessageArgs"], serde_json::json!(["unknown", "500"]));
/// assert!(record["Oem"]["Qrab"]["MissedEvents"].is_null());
/// assert_eq!(record["Oem"]["Qrab"]["Reason"], "SequenceRestarted");
/// ```
pub fn sequence_restarted_event_json(after: u64, resumes_at: Option<u64>) -> Value {
    gap_json(GapCause::SequenceRestarted, after, None, resumes_at)
}

pub(crate) fn gap_json(
    cause: GapCause,
    after: u64,
    missed: Option<u64>,
    resumes_at: Option<u64>,
) -> Value {
    let (id, reason, message) = match (cause, missed) {
        (GapCause::Evicted, Some(missed)) => (
            format!("missed-{after}"),
            "Evicted",
            format!(
                "{missed} QMP event(s) after sequence {after} were evicted from the event history before they were delivered."
            ),
        ),
        _ => (
            format!("restarted-{after}"),
            "SequenceRestarted",
            format!(
                "The event sequence restarted after sequence {after} because the VM manager restarted; an unknown number of QMP events may have been missed."
            ),
        ),
    };
    notice(
        id,
        "Warning",
        message,
        MISSED_MESSAGE,
        vec![
            missed.map_or_else(|| "unknown".into(), |missed| missed.to_string()),
            after.to_string(),
        ],
        json!({
            "@odata.type": "#QrabEventGap.v1_0_0.QrabEventGap",
            "Reason": reason,
            "MissedEvents": missed,
            "After": after,
            "OldestAvailableSequence": resumes_at,
        }),
    )
}

/// The SSE notice for a new `LogServices/Events` `Oem.Qrab.QmpDropped` total.
///
/// ```
/// let notice = qrab_redfish::qmp_dropped_event_json(2);
/// assert_eq!(notice["Events"][0]["MessageId"], "Qrab.1.0.QmpEventsDropped");
/// assert_eq!(notice["Events"][0]["Oem"]["Qrab"]["QmpDropped"], 2);
/// assert_eq!(qrab_redfish::qmp_dropped_event_json(0)["Events"][0]["Severity"], "OK");
/// ```
pub fn qmp_dropped_event_json(total: u64) -> Value {
    notice(
        format!("qmp-dropped-{total}"),
        if total > 0 { "Warning" } else { "OK" },
        format!("The QMP client has discarded {total} QEMU event(s) since the manager started."),
        DROPPED_MESSAGE,
        vec![total.to_string()],
        json!({
            "@odata.type": "#QrabQmpDropped.v1_0_0.QrabQmpDropped",
            "QmpDropped": total,
        }),
    )
}

pub const MISSED_MESSAGE: &str = "Qrab.1.0.EventsMissed";
pub const DROPPED_MESSAGE: &str = "Qrab.1.0.QmpEventsDropped";

pub(crate) fn bad_cursor(message: String) -> Failure {
    Failure::new(
        StatusCode::BAD_REQUEST,
        "QueryParameterValueFormatError",
        message,
        "Pass the last received SSE id (<epoch>.<sequence>, or a decimal QMP sequence), once.",
    )
}

/// The stream's resume cursor: the `Last-Event-ID` header, else the `after`
/// query parameter, else none (start at the newest event). Both take an
/// [`EventCursor`]. The header wins because a browser's automatic reconnect
/// repeats the original URL but sends the newest id it received; a malformed
/// header is ignored. Other query parameters are ignored.
///
/// ```
/// use axum::http::HeaderMap;
/// use qrab_redfish::{resume_cursor, EventCursor};
/// let none = HeaderMap::new();
/// assert_eq!(resume_cursor(&none, Some("after=7")).unwrap(), Some(EventCursor::new(None, 7)));
/// let mut header = HeaderMap::new();
/// header.insert("last-event-id", "9".parse().unwrap());
/// assert_eq!(resume_cursor(&header, Some("after=7")).unwrap(), Some(EventCursor::new(None, 9)));
/// header.insert("last-event-id", "0123456789abcdef.9".parse().unwrap());
/// assert_eq!(
///     resume_cursor(&header, Some("after=7")).unwrap(),
///     Some(EventCursor::new(Some("0123456789abcdef"), 9))
/// );
/// assert_eq!(
///     resume_cursor(&none, Some("after=0123456789abcdef.7")).unwrap(),
///     Some(EventCursor::new(Some("0123456789abcdef"), 7))
/// );
/// assert_eq!(resume_cursor(&none, None).unwrap(), None);
/// assert!(resume_cursor(&none, Some("after=-1")).is_err());
/// assert!(resume_cursor(&none, Some("after=1&after=2")).is_err());
/// assert!(resume_cursor(&none, Some("after=.7")).is_err());
/// ```
pub fn resume_cursor(
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<Option<EventCursor>, Failure> {
    let mut after = None;
    for pair in query.unwrap_or("").split('&') {
        let Some(value) = pair.strip_prefix("after=") else {
            continue;
        };
        if after.is_some() {
            return Err(bad_cursor("The query parameter after is repeated.".into()));
        }
        let shown: String = value.chars().take(32).collect();
        after = Some(value.parse::<EventCursor>().map_err(|()| {
            bad_cursor(format!(
                "The value {shown:?} for the query parameter after is not an event stream cursor."
            ))
        })?);
    }
    let header = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    Ok(header.or(after))
}

/// Live events close on credential expiry or session revocation. A stream
/// opened with a session keeps the session in use, so the session does not
/// idle out while the stream is open; the stream ends when the session is
/// deleted or reaches its absolute limit
/// ([`crate::auth::Authenticator::stream_expiry`]).
///
/// Only QMP events carry an SSE `id` (their [`EventCursor`]). Gap and
/// QMP-dropped notices omit it, so the client's Last-Event-ID stays the last
/// QMP event it received: a resume neither skips events nor depends on notice
/// ordering.
/// A gap is reported whenever the cursor falls behind the retained history
/// (an evicted resume cursor or a reader slower than the history) or names an
/// earlier manager numbering (see [`read_after`]); the dropped total is sent
/// at open when nonzero and again on every change.
pub(crate) async fn sse(
    State(app): State<AppState>,
    headers: HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Result<Response, Failure> {
    let who = principal(&app, &headers).await?;
    let resume = resume_cursor(&headers, query.as_deref())?;
    let permit = app.streams.admit(&who)?;
    let payload = Payload::for_role(who.role);
    let cursor = resume.unwrap_or_else(|| EventCursor::latest(&app.control.events(None, 1)));
    let expires = app.auth.stream_expiry(&who).unwrap_or_default();
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(expires.saturating_sub(now_secs()));
    let state = (
        app,
        cursor,
        0u64,
        std::collections::VecDeque::<(Option<String>, Value)>::new(),
        permit,
        who,
    );
    let stream = futures_util::stream::unfold(
        state,
        move |(app, mut cursor, mut dropped, mut queue, permit, who)| async move {
            loop {
                if tokio::time::Instant::now() >= deadline || app.auth.stream_expiry(&who).is_none()
                {
                    return None;
                }
                if let Some((id, value)) = queue.pop_front() {
                    let mut event =
                        Event::default().data(serde_json::to_string(&value).unwrap_or_default());
                    if let Some(id) = id {
                        event = event.id(id);
                    }
                    let item: Result<Event, Infallible> = Ok(event);
                    return Some((item, (app, cursor, dropped, queue, permit, who)));
                }
                if tokio::time::Instant::now() >= deadline {
                    return None;
                }
                let (page, gap, next) =
                    read_after(&cursor, |after| app.control.events(Some(after), 64));
                if let Some(gap) = gap {
                    queue.push_back((None, gap.json()));
                }
                if page.qmp_dropped != dropped {
                    dropped = page.qmp_dropped;
                    queue.push_back((None, qmp_dropped_event_json(dropped)));
                }
                cursor = next;
                let epoch = page.epoch.as_deref();
                queue.extend(page.events.iter().map(|event| {
                    (
                        Some(EventCursor::new(epoch, event.seq).to_string()),
                        qmp_event(event, epoch, payload),
                    )
                }));
                if queue.is_empty() {
                    tokio::select! {
                        () = app.control.wait_events(cursor.seq) => {}
                        () = app.control.wait_qmp_dropped(dropped) => {}
                        () = tokio::time::sleep_until(deadline) => return None,
                        () = tokio::time::sleep(Duration::from_secs(1)) => {},
                    }
                }
            }
        },
    );
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(name: &str) -> Principal {
        Principal {
            subject: format!("local:{name}"),
            ..crate::sessions::tests::user()
        }
    }

    #[test]
    fn streams_are_bounded_in_all_and_for_each_account() {
        let streams = Arc::new(Streams::new(STREAMS));
        let refusal = |name: &str| streams.admit(&account(name)).err().expect("refused");
        let mut held = Vec::new();
        let mut shares_full = Vec::new();
        // Each account fills its share and no more; the others keep theirs.
        for n in 0..STREAMS / ACCOUNT_STREAMS {
            let name = n.to_string();
            for _ in 0..ACCOUNT_STREAMS {
                held.push(streams.admit(&account(&name)).unwrap());
            }
            shares_full.push(refusal(&name));
        }
        assert_eq!(streams.available(), 0);
        let full = refusal("other");
        assert_eq!(full.message, "Too many event streams are open.");
        for share_full in shares_full {
            assert_eq!(
                share_full.message,
                "Too many event streams are open for this account."
            );
            assert_eq!(
                (share_full.status, share_full.message_id),
                (full.status, full.message_id)
            );
        }
        // A closed stream's place is free for any account.
        held.swap_remove(0);
        assert_eq!(streams.available(), 1);
        held.push(streams.admit(&account("other")).unwrap());
        drop(held);
        assert_eq!(streams.available(), STREAMS);
    }
}
