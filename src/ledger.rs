//! The lease ledger: one JSON file per lease in a shared directory, changed only while holding the
//! ledger lock (see `run.rs`). A lease reserves VRAM for a job from the moment it is admitted until
//! the job and every process that inherited its `VRAMORAMA_LEASE` tag have exited.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::json::{self, Value, obj};

pub const LEASE_VAR: &str = "VRAMORAMA_LEASE";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Queued behind earlier leases or waiting for memory.
    Waiting,
    /// Admitted: its reservation counts against the card.
    Admitted,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lease {
    pub id: String,
    pub state: State,
    pub vram_mib: u64,
    /// Owner key at request time (label, `claude:<id>`, or agent), for display.
    pub owner: Option<String>,
    /// The agent session that asked (`claude:<id>`, `codex:<id>`), even when `owner` is a label.
    pub session: Option<String>,
    pub cmd: String,
    pub cwd: Option<String>,
    /// The `vramorama run` process holding the request.
    pub runner_pid: u32,
    pub runner_started: Option<u64>,
    /// The job, once started.
    pub job_pid: Option<u32>,
    pub job_started: Option<u64>,
    /// Unix seconds.
    pub created: f64,
    pub admitted_at: Option<f64>,
    /// `run --after` targets, as `after::Target::label` writes them.
    pub after: Vec<String>,
    /// Waiting only because an `--after` target has not unloaded yet (see `may_admit_backfill`).
    pub deferred: bool,
    /// Last `vramorama renew` or `tag`, unix seconds: restarts the reservation's grace period.
    pub renewed_at: Option<f64>,
    /// How long the lease stays pending after its grace period (`run --pending-secs`); None: `PENDING_SECS`.
    pub pending_secs: Option<f64>,
    /// Processes attributed to this lease with `vramorama tag` (pid and creation time): their memory
    /// counts as the lease's own, like a process that inherited its tag.
    pub tagged: Vec<(u32, Option<u64>)>,
    /// The fall-off of this lease's reservation has been logged (once, by a waiting `run`).
    pub lapse_logged: bool,
    /// Set by `vramorama preempt` to ask this lease's supervisor to stop its job and push it back into the queue.
    pub requeue_requested: bool,
}

impl Lease {
    pub fn to_json(&self) -> Value {
        obj([
            ("id", self.id.as_str().into()),
            ("state", if self.state == State::Admitted { "admitted" } else { "waiting" }.into()),
            ("vram_mib", self.vram_mib.into()),
            ("owner", self.owner.clone().into()),
            ("session", self.session.clone().into()),
            ("cmd", self.cmd.as_str().into()),
            ("cwd", self.cwd.clone().into()),
            ("runner_pid", self.runner_pid.into()),
            ("runner_started", self.runner_started.map(|t| t.to_string()).into()),
            ("job_pid", self.job_pid.into()),
            ("job_started", self.job_started.map(|t| t.to_string()).into()),
            ("created", self.created.into()),
            ("admitted_at", self.admitted_at.into()),
            ("after", Value::Arr(self.after.iter().map(|t| t.as_str().into()).collect())),
            ("deferred", self.deferred.into()),
            ("renewed_at", self.renewed_at.into()),
            ("pending_secs", self.pending_secs.into()),
            (
                "tagged",
                Value::Arr(
                    self.tagged
                        .iter()
                        .map(|(p, t)| match t {
                            Some(t) => format!("{p}:{t}"),
                            None => p.to_string(),
                        })
                        .map(|s| s.as_str().into())
                        .collect(),
                ),
            ),
            ("lapse_logged", self.lapse_logged.into()),
            ("requeue_requested", self.requeue_requested.into()),
        ])
    }

    pub fn from_json(v: &Value) -> Option<Lease> {
        let ft = |k: &str| v.str(k).and_then(|s| s.parse::<u64>().ok());
        Some(Lease {
            id: v.str("id")?.to_string(),
            state: match v.str("state")? {
                "admitted" => State::Admitted,
                "waiting" => State::Waiting,
                _ => return None,
            },
            vram_mib: v.f64("vram_mib")? as u64,
            owner: v.str("owner").map(str::to_string),
            session: v.str("session").map(str::to_string),
            cmd: v.str("cmd").unwrap_or_default().to_string(),
            cwd: v.str("cwd").map(str::to_string),
            runner_pid: v.f64("runner_pid")? as u32,
            runner_started: ft("runner_started"),
            job_pid: v.f64("job_pid").map(|p| p as u32),
            job_started: ft("job_started"),
            created: v.f64("created")?,
            admitted_at: v.f64("admitted_at"),
            // Leases written before 0.13 have neither field.
            after: v
                .arr("after")
                .iter()
                .filter_map(|t| match t {
                    Value::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            deferred: matches!(v.get("deferred"), Some(Value::Bool(true))),
            // Leases written before 0.16 have none of these.
            renewed_at: v.f64("renewed_at"),
            pending_secs: v.f64("pending_secs"),
            tagged: v
                .arr("tagged")
                .iter()
                .filter_map(|t| match t {
                    Value::Str(s) => {
                        let (p, t) = s.split_once(':').map_or((s.as_str(), None), |(p, t)| (p, t.parse().ok()));
                        Some((p.parse().ok()?, t))
                    }
                    _ => None,
                })
                .collect(),
            lapse_logged: matches!(v.get("lapse_logged"), Some(Value::Bool(true))),
            requeue_requested: matches!(v.get("requeue_requested"), Some(Value::Bool(true))),
        })
    }
}

/// `9G`, `9GB`, `9GiB`, `9.5g`, `9000M`, `9000MiB`, or a bare number of MiB.
pub fn parse_size_mib(s: &str) -> Result<u64, String> {
    let t = s.trim().to_ascii_lowercase();
    let split = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: f64 = num.parse().map_err(|_| format!("not a size: {s}"))?;
    let scale = match unit.trim() {
        "" | "m" | "mb" | "mib" => 1.0,
        "g" | "gb" | "gib" => 1024.0,
        _ => return Err(format!("unknown unit in {s}; use M or G")),
    };
    let mib = (n * scale).round();
    if !(1.0..=1_048_576.0).contains(&mib) {
        return Err(format!("size out of range: {s}"));
    }
    Ok(mib as u64)
}

/// How long after admission a lease's unallocated remainder stays reserved: long enough for a job
/// to start and load its model. After that a lease is charged only for what its processes hold,
/// so a queue runner that leased memory and then sat empty, or a job that asked for more than it
/// uses, does not keep memory from everyone else indefinitely.
pub const RESERVE_GRACE_SECS: f64 = 600.0;

/// How long a lease whose grace period ran out stays pending before its reservation falls off: its
/// whole unallocated remainder still counts, so nothing is admitted onto that memory, and an agent can
/// `vramorama tag` the processes that hold it (WSL's `vmwp.exe` is not tagged with the lease) or
/// `renew` the lease before it does. 2026-11-25: a 15 GiB lease sat 844 s loading a model inside WSL,
/// its reservation dropped at 600 s, and the next job was admitted onto the same memory.
pub const PENDING_SECS: f64 = 600.0;

/// Where `l`'s reservation stands at unix time `now`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reservation {
    /// Within the grace period (or not admitted): reserved in full.
    Held,
    /// Grace over; still reserved in full for `left` more seconds unless tagged or renewed.
    Pending { left: f64 },
    /// Fallen off: the lease is charged only for what its own processes hold.
    Lapsed,
}

pub fn reservation(l: &Lease, now: f64) -> Reservation {
    let Some(admitted) = l.admitted_at.filter(|_| l.state == State::Admitted) else { return Reservation::Held };
    let start = l.renewed_at.map_or(admitted, |r| r.max(admitted));
    let over = now - start - RESERVE_GRACE_SECS;
    if over <= 0.0 {
        return Reservation::Held;
    }
    let pending = l.pending_secs.unwrap_or(PENDING_SECS).max(0.0);
    if over <= pending { Reservation::Pending { left: pending - over } } else { Reservation::Lapsed }
}

/// Whether `l`'s reservation has fallen off at unix time `now` (see `PENDING_SECS`).
pub fn reservation_lapsed(l: &Lease, now: f64) -> bool {
    reservation(l, now) == Reservation::Lapsed
}

/// Memory admitted leases have reserved but their processes have not allocated yet (a model
/// still loading). Counting it is what stops a second job starting on memory the first is about
/// to take. Lapsed reservations count nothing; pending ones count in full.
pub fn outstanding(leases: &[Lease], usage: &HashMap<String, u64>, now: f64) -> u64 {
    leases
        .iter()
        .filter(|l| l.state == State::Admitted && !reservation_lapsed(l, now))
        .map(|l| l.vram_mib.saturating_sub(usage.get(&l.id).copied().unwrap_or(0)))
        .sum()
}

/// The pending leases that still hold memory back, for the lines of the requests they block: id, MiB
/// still reserved, whole minutes left (rounded up, so the text changes once a minute at most).
pub fn pending(leases: &[Lease], usage: &HashMap<String, u64>, now: f64) -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    for l in leases {
        if let Reservation::Pending { left } = reservation(l, now) {
            let mib = l.vram_mib.saturating_sub(usage.get(&l.id).copied().unwrap_or(0));
            if mib > 0 {
                out.push((l.id.clone(), mib, (left / 60.0).ceil() as u64));
            }
        }
    }
    out
}

/// Growth in committed memory (in use plus outstanding reservations) during the settle period
/// that restarts it. Leased jobs filling their reservations do not change the committed total;
/// a job started without `vramorama run` loading its model does, and admitting on top of it is
/// how two jobs end up on memory only one of them can have.
pub const SETTLE_GROWTH_MIB: u64 = 256;

/// Whether committed memory has grown enough since `base` to restart the settle period.
pub fn still_growing(base: u64, committed: u64) -> bool {
    committed > base + SETTLE_GROWTH_MIB
}

/// MiB a new admission may take: card total minus what is in use (by anyone, leased or not),
/// minus outstanding reservations, minus headroom. Negative when over-committed.
pub fn available(total: u64, used: u64, outstanding: u64, headroom: u64) -> i64 {
    total as i64 - used as i64 - outstanding as i64 - headroom as i64
}

/// Default slack (MiB) above a lease's declared VRAM before it counts as overrunning its lease.
pub const OVERRUN_SLACK_MIB: u64 = 512;

/// Default minimum free MiB (above `headroom`) below which an overrun triggers preemption of the newest lease.
pub const OVERRUN_MIN_FREE_MIB: u64 = 1536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overrun {
    pub id: String,
    pub leased_mib: u64,
    pub used_mib: u64,
    pub over_mib: u64,
}

/// Admitted leases whose actual VRAM usage exceeds `vram_mib + slack_mib`, oldest first.
pub fn overruns(leases: &[Lease], usage: &HashMap<String, u64>, slack_mib: u64) -> Vec<Overrun> {
    leases
        .iter()
        .filter(|l| l.state == State::Admitted)
        .filter_map(|l| {
            let used = usage.get(&l.id).copied().unwrap_or(0);
            (used > l.vram_mib.saturating_add(slack_mib)).then(|| Overrun {
                id: l.id.clone(),
                leased_mib: l.vram_mib,
                used_mib: used,
                over_mib: used.saturating_sub(l.vram_mib),
            })
        })
        .collect()
}

/// Pick the 2nd (most recently admitted) lease to push back into the queue when actual use vs. projected
/// leases leaves the card too tight. Returns `None` when fewer than 2 leases are admitted, no admitted
/// lease exceeds `vram_mib + slack_mib`, or free memory is still comfortably above `headroom_mib + min_free_mib`.
pub fn overrun_victim(
    leases: &[Lease],
    usage: &HashMap<String, u64>,
    card_total_mib: u64,
    used_on_card_mib: u64,
    headroom_mib: u64,
    slack_mib: u64,
    min_free_mib: u64,
) -> Option<Overrun> {
    let admitted: Vec<&Lease> = leases.iter().filter(|l| l.state == State::Admitted).collect();
    if admitted.len() < 2 {
        return None;
    }
    let ovs = overruns(leases, usage, slack_mib);
    if ovs.is_empty() {
        return None;
    }
    let pressure_threshold = card_total_mib.saturating_sub(headroom_mib).saturating_sub(min_free_mib);
    if used_on_card_mib < pressure_threshold {
        return None;
    }
    let mut by_newest = admitted;
    by_newest.sort_by(|a, b| {
        (b.admitted_at.unwrap_or(0.0), b.created, &b.id)
            .partial_cmp(&(a.admitted_at.unwrap_or(0.0), a.created, &a.id))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // Always push back the 2nd (most recently admitted) lease so the first/oldest keeps the card cleanly.
    let victim = by_newest[0];
    let used = usage.get(&victim.id).copied().unwrap_or(0);
    Some(Overrun {
        id: victim.id.clone(),
        leased_mib: victim.vram_mib,
        used_mib: used,
        over_mib: used.saturating_sub(victim.vram_mib),
    })
}

/// First come, first served: `me` goes when it fits and nothing that queued earlier is still
/// waiting. A big request at the head of the queue holds back smaller ones behind it, so it
/// cannot be starved.
pub fn may_admit(me: &Lease, leases: &[Lease], available: i64) -> bool {
    let ahead = leases.iter().any(|l| l.id != me.id && l.state == State::Waiting && earlier(l, me));
    !ahead && me.vram_mib as i64 <= available
}

/// Like `may_admit`, but a small request may go ahead of a larger one that cannot start yet
/// (backfill), so a request that is waiting for a 12 GiB gap does not idle a card that has 5 GiB free
/// for hours. It may jump the queue only if it still fits and every earlier waiting request would
/// still fit on the card once `me` is running: `capacity` is the card's total less headroom. Then `me`
/// can delay an earlier request only for as long as `me` runs, never push it out of reach. An earlier
/// request that is `deferred` (still waiting for its `--after` work to unload) cannot start yet either,
/// whatever the free memory says.
pub fn may_admit_backfill(me: &Lease, leases: &[Lease], available: i64, capacity: u64) -> bool {
    if me.vram_mib as i64 > available {
        return false;
    }
    leases
        .iter()
        .filter(|l| l.id != me.id && l.state == State::Waiting && earlier(l, me))
        .all(|l| (l.deferred || l.vram_mib as i64 > available) && l.vram_mib + me.vram_mib <= capacity)
}

/// The earlier waiting requests `me` would go ahead of by backfilling (empty when it is first in line).
pub fn jumped(me: &Lease, leases: &[Lease]) -> Vec<String> {
    leases
        .iter()
        .filter(|l| l.id != me.id && l.state == State::Waiting && earlier(l, me))
        .map(|l| l.id.clone())
        .collect()
}

pub fn queue_position(me: &Lease, leases: &[Lease]) -> usize {
    leases.iter().filter(|l| l.id != me.id && l.state == State::Waiting && earlier(l, me)).count()
}

fn earlier(a: &Lease, b: &Lease) -> bool {
    (a.created, &a.id) < (b.created, &b.id)
}

/// `~/.vramorama` (`%USERPROFILE%\.vramorama`), or `VRAMORAMA_HOME` when set.
///
/// Not under `%LOCALAPPDATA%`: the Claude and ChatGPT desktop apps are MSIX packages, and Windows
/// redirects files that processes inside a package create under `AppData` to that package's own
/// folder (`%LOCALAPPDATA%\Packages\<package>\LocalCache`). Every agent app would then queue in a
/// ledger of its own that the others cannot see (seen 2026-10-12: Claude sessions' leases were in
/// the Claude package's folder, and `%LOCALAPPDATA%\vramorama` did not exist). The profile folder
/// itself is not redirected, which is why `~/.claude` and `~/.codex` are shared by all of them.
pub fn dir() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    dir_from(var("VRAMORAMA_HOME"), var("USERPROFILE"), var("HOME"))
}

fn dir_from(explicit: Option<PathBuf>, profile: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    explicit.or_else(|| profile.or(home).map(|h| h.join(".vramorama")))
}

/// Where vramorama 0.5 and earlier kept the ledger (`%LOCALAPPDATA%\vramorama`). Jobs those
/// versions queued keep using it until they finish, so it is read too (never written): new
/// requests queue behind its waiting leases and count its reservations. Not with `VRAMORAMA_HOME`.
pub fn legacy_dir() -> Option<PathBuf> {
    if std::env::var_os("VRAMORAMA_HOME").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let old = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("vramorama");
    (Some(&old) != dir().as_ref() && old.join("leases").is_dir()).then_some(old)
}

pub fn leases_dir(root: &Path) -> PathBuf {
    root.join("leases")
}

/// Every readable lease, oldest first. Unreadable files are skipped (a writer may have died
/// mid-write; it only ever replaces whole files by rename, so this is rare).
pub fn read_all(root: &Path) -> Vec<Lease> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(leases_dir(root)) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "json") {
            if let Some(l) =
                std::fs::read_to_string(&p).ok().and_then(|t| json::parse(&t).ok()).and_then(|v| Lease::from_json(&v))
            {
                out.push(l);
            }
        }
    }
    out.sort_by(|a, b| a.created.total_cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    out
}

pub fn write(root: &Path, lease: &Lease) -> Result<(), String> {
    let dir = leases_dir(root);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!("{}.tmp", lease.id));
    let dst = dir.join(format!("{}.json", lease.id));
    std::fs::write(&tmp, lease.to_json().to_string()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &dst).map_err(|e| format!("{}: {e}", dst.display()))
}

/// Like `write`, for the `run` process that owns `lease`: keeps what others recorded in the file for the
/// same admission (`renew`, `tag`, the logged fall-off), which this process's copy does not have.
pub fn write_keep(root: &Path, lease: &Lease) -> Result<(), String> {
    let mut l = lease.clone();
    let old = std::fs::read_to_string(leases_dir(root).join(format!("{}.json", l.id)))
        .ok()
        .and_then(|t| json::parse(&t).ok())
        .and_then(|v| Lease::from_json(&v));
    if let Some(old) =
        old.filter(|o| o.state == State::Admitted && l.state == State::Admitted && o.admitted_at == l.admitted_at)
    {
        l.renewed_at = old.renewed_at;
        l.tagged = old.tagged;
        l.lapse_logged = old.lapse_logged;
        l.requeue_requested = l.requeue_requested || old.requeue_requested;
    }
    write(root, &l)
}

pub fn remove(root: &Path, id: &str) {
    std::fs::remove_file(leases_dir(root).join(format!("{id}.json"))).ok();
}

/// 8 random hex digits, from the standard library's per-process random hash keys.
pub fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    h.write_u32(std::process::id());
    format!("{:08x}", h.finish() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(id: &str, state: State, vram: u64, created: f64) -> Lease {
        Lease {
            id: id.into(),
            state,
            vram_mib: vram,
            owner: Some("lr-sweep".into()),
            session: Some("claude:5f3c1e2a".into()),
            cmd: r#"python.exe -u train.py --lr 1e-4 "a b""#.into(),
            cwd: None,
            runner_pid: 100,
            runner_started: Some(133_000_000_000_000_000),
            job_pid: None,
            job_started: None,
            created,
            admitted_at: None,
            after: Vec::new(),
            deferred: false,
            renewed_at: None,
            pending_secs: None,
            tagged: Vec::new(),
            lapse_logged: false,
            requeue_requested: false,
        }
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size_mib("9G"), Ok(9216));
        assert_eq!(parse_size_mib("9.5gib"), Ok(9728));
        assert_eq!(parse_size_mib("9000M"), Ok(9000));
        assert_eq!(parse_size_mib(" 512 "), Ok(512));
        assert!(parse_size_mib("9T").is_err());
        assert!(parse_size_mib("0").is_err());
        assert!(parse_size_mib("lots").is_err());
    }

    #[test]
    fn json_round_trip() {
        let mut l = lease("ab12cd34", State::Admitted, 9216, 1_791_432_528.5);
        l.job_pid = Some(4242);
        l.job_started = Some(134_045_000_000_000_123);
        l.admitted_at = Some(1_791_432_530.0);
        l.after = vec!["session:claude:2b87abc0".into(), "pid:77".into()];
        l.deferred = true;
        l.renewed_at = Some(1_791_433_000.5);
        l.pending_secs = Some(300.0);
        l.tagged = vec![(77, Some(134_045_000_000_000_999)), (78, None)];
        l.lapse_logged = true;
        let back = Lease::from_json(&json::parse(&l.to_json().to_string()).unwrap()).unwrap();
        assert_eq!(back, l);
    }

    #[test]
    fn reservations_count_until_allocated() {
        let a = lease("a", State::Admitted, 9000, 1.0);
        let b = lease("b", State::Admitted, 2000, 2.0);
        let w = lease("w", State::Waiting, 4000, 3.0);
        let usage = HashMap::from([("a".to_string(), 6000u64), ("b".to_string(), 2500u64)]);
        // a has 3000 still to come; b is over its reservation (counts 0 outstanding, its real use is in `used`).
        assert_eq!(outstanding(&[a.clone(), b.clone(), w.clone()], &usage, 0.0), 3000);
        // 16000 total, 8500 in use, 3000 outstanding, 512 headroom.
        assert_eq!(available(16000, 8500, 3000, 512), 3988);
        assert!(!may_admit(&w, &[a.clone(), b.clone(), w.clone()], 3988));
        assert!(may_admit(&w, &[a, b, w.clone()], 4000));
    }

    #[test]
    fn reservations_lapse_after_the_grace_period() {
        // The phantom of 2026-10-11: a queue runner admitted for 3 GiB, holding nothing for 25 hours.
        let mut q = lease("q", State::Admitted, 3072, 0.0);
        q.admitted_at = Some(1000.0);
        let mut loading = lease("l", State::Admitted, 9216, 0.0);
        loading.admitted_at = Some(1000.0 + 25.0 * 3600.0 - 60.0);
        let usage = HashMap::from([("l".to_string(), 2000u64)]);
        let now = 1000.0 + 25.0 * 3600.0;
        assert!(reservation_lapsed(&q, now));
        assert!(!reservation_lapsed(&loading, now));
        assert_eq!(outstanding(&[q.clone(), loading.clone()], &usage, now), 9216 - 2000);
        // Within the grace period the queue runner's reservation still counts.
        assert_eq!(outstanding(&[q.clone()], &usage, 1000.0 + RESERVE_GRACE_SECS - 1.0), 3072);
        // A waiting request is never lapsed: it has not been admitted.
        assert!(!reservation_lapsed(&lease("w", State::Waiting, 100, 0.0), now));
    }

    #[test]
    fn a_lapsing_lease_is_pending_before_it_falls_off() {
        // 2026-11-25: 15000 MiB loading a model inside WSL (844 s), invisible to the lease's usage.
        let mut l = lease("wsl", State::Admitted, 15000, 0.0);
        l.admitted_at = Some(1000.0);
        let usage = HashMap::new();
        let at = |t: f64| 1000.0 + t;
        assert_eq!(reservation(&l, at(599.0)), Reservation::Held);
        assert_eq!(reservation(&l, at(RESERVE_GRACE_SECS + 1.0)), Reservation::Pending { left: PENDING_SECS - 1.0 });
        // Still reserved in full at 844 s, so the next job is not admitted onto it.
        assert_eq!(outstanding(&[l.clone()], &usage, at(844.0)), 15000);
        assert_eq!(pending(&[l.clone()], &usage, at(844.0)), [("wsl".to_string(), 15000, 6)]);
        assert!(pending(&[l.clone()], &usage, at(100.0)).is_empty());
        // Past the pending timeout it falls off, as before.
        let gone = at(RESERVE_GRACE_SECS + PENDING_SECS + 1.0);
        assert!(reservation_lapsed(&l, gone));
        assert_eq!(outstanding(&[l.clone()], &usage, gone), 0);
        // A renewal restarts the grace period.
        l.renewed_at = Some(gone);
        assert_eq!(reservation(&l, gone + 10.0), Reservation::Held);
        assert_eq!(outstanding(&[l.clone()], &usage, gone + 10.0), 15000);
        // Attributed usage counts as the lease's own: only the remainder is outstanding.
        let tagged = HashMap::from([("wsl".to_string(), 14000u64)]);
        assert_eq!(outstanding(&[l.clone()], &tagged, gone + 10.0), 1000);
        // --pending-secs 0 is the old behaviour: it falls off when the grace period ends.
        l.renewed_at = None;
        l.pending_secs = Some(0.0);
        assert!(reservation_lapsed(&l, at(RESERVE_GRACE_SECS + 1.0)));
    }

    #[test]
    fn a_0_15_lease_file_reads_as_pending_capable() {
        let old =
            json::parse(r#"{"id":"x","state":"admitted","vram_mib":5,"runner_pid":1,"created":1,"admitted_at":2}"#)
                .unwrap();
        let l = Lease::from_json(&old).unwrap();
        assert!(l.renewed_at.is_none() && l.tagged.is_empty() && !l.lapse_logged);
        assert_eq!(reservation(&l, 2.0 + RESERVE_GRACE_SECS + 1.0), Reservation::Pending { left: PENDING_SECS - 1.0 });
        // The new fields are extra keys beside the ones 0.15 reads.
        let v = json::parse(&l.to_json().to_string()).unwrap();
        assert_eq!(v.str("state"), Some("admitted"));
        assert_eq!(v.f64("admitted_at"), Some(2.0));
    }

    #[test]
    fn the_runner_keeps_a_renewal_made_since_its_last_write() {
        let root = std::env::temp_dir().join(format!("vramorama-keep-{}", std::process::id()));
        let mut mine = lease("kkkkkkkk", State::Admitted, 100, 1.0);
        mine.admitted_at = Some(50.0);
        write(&root, &mine).unwrap();
        let mut theirs = mine.clone();
        theirs.renewed_at = Some(900.0);
        theirs.tagged = vec![(9, None)];
        write(&root, &theirs).unwrap();
        mine.job_pid = Some(4);
        write_keep(&root, &mine).unwrap();
        let got = &read_all(&root)[0];
        assert_eq!((got.job_pid, got.renewed_at, got.tagged.clone()), (Some(4), Some(900.0), vec![(9, None)]));
        // A new admission starts clean.
        mine.admitted_at = Some(5000.0);
        write_keep(&root, &mine).unwrap();
        assert!(read_all(&root)[0].renewed_at.is_none());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn settle_restarts_while_committed_memory_grows() {
        assert!(!still_growing(6000, 6000));
        assert!(!still_growing(6000, 6000 + SETTLE_GROWTH_MIB));
        assert!(still_growing(6000, 6000 + SETTLE_GROWTH_MIB + 1));
        assert!(!still_growing(6000, 5000), "memory being freed does not delay admission");
    }

    #[test]
    fn first_come_first_served() {
        let big = lease("big", State::Waiting, 12000, 1.0);
        let small = lease("small", State::Waiting, 1000, 2.0);
        let all = [big.clone(), small.clone()];
        assert!(!may_admit(&small, &all, 8000), "small must not jump the queue");
        assert!(!may_admit(&big, &all, 8000));
        assert!(may_admit(&big, &all, 12000));
        assert_eq!(queue_position(&small, &all), 1);
        assert_eq!(queue_position(&big, &all), 0);
    }

    #[test]
    fn backfill_lets_a_small_request_use_a_gap_a_blocked_big_one_cannot() {
        // 2026-10-15: a 12 GiB request waited 6 h behind a job using 10.5 GiB; 4.8 GiB sat free.
        let big = lease("big", State::Waiting, 12288, 1.0);
        let small = lease("small", State::Waiting, 3072, 2.0);
        let all = [big.clone(), small.clone()];
        let capacity = 15915 - 512;
        assert!(!may_admit(&small, &all, 4854), "strict first-come-first-served still refuses");
        assert!(may_admit_backfill(&small, &all, 4854, capacity));
        assert_eq!(jumped(&small, &all), ["big"]);
        // It must still fit now.
        assert!(!may_admit_backfill(&small, &all, 3000, capacity));
        // A request that would leave the big one unable to fit even on an empty card may not jump:
        // 15403 - 4096 = 11307 < 12288.
        let medium = lease("medium", State::Waiting, 4096, 3.0);
        assert!(!may_admit_backfill(&medium, &[big.clone(), medium.clone()], 4854, capacity));
        // An earlier request that does fit now is served first, not jumped.
        let fits = lease("fits", State::Waiting, 2000, 0.5);
        assert!(!may_admit_backfill(&small, &[fits, small.clone()], 4854, capacity));
        // The head of the queue is admitted as usual.
        assert!(may_admit_backfill(&big, &all, 12288, capacity));
    }

    #[test]
    fn a_deferred_request_can_be_backfilled_but_never_pushed_out_of_reach() {
        // 2026-11-04: an 11 GiB lease waited for another session's two llama-servers to unload.
        let capacity = 15915 - 512;
        let mut after = lease("after", State::Waiting, 11264, 1.0);
        after.deferred = true;
        let small = lease("small", State::Waiting, 3072, 2.0);
        let big = lease("big", State::Waiting, 8192, 3.0);
        // The card is free, but `after` waits on its target: a small job may use the time.
        assert!(may_admit_backfill(&small, &[after.clone(), small.clone()], 15000, capacity));
        // One that would leave `after` unable to fit on an otherwise empty card may not.
        assert!(!may_admit_backfill(&big, &[after.clone(), big.clone()], 15000, capacity));
        // Strict first come, first served still waits behind it.
        assert!(!may_admit(&small, &[after.clone(), small.clone()], 15000));
        // Once its targets have unloaded it is an ordinary waiting request again, served first.
        after.deferred = false;
        assert!(!may_admit_backfill(&small, &[after.clone(), small.clone()], 15000, capacity));
        // Old ledger files without the fields read as not deferred.
        let old = json::parse(r#"{"id":"x","state":"waiting","vram_mib":1,"runner_pid":1,"created":1}"#).unwrap();
        let l = Lease::from_json(&old).unwrap();
        assert!(!l.deferred && l.after.is_empty());
    }

    #[test]
    fn ledger_lives_in_the_profile_folder() {
        let p = |s: &str| Some(PathBuf::from(s));
        assert_eq!(
            dir_from(None, p(r"C:\Users\me"), p("/ignored")),
            Some(PathBuf::from(r"C:\Users\me").join(".vramorama"))
        );
        assert_eq!(dir_from(p("/tmp/scratch"), p(r"C:\Users\me"), None), p("/tmp/scratch"));
        assert_eq!(dir_from(None, None, p("/home/me")), Some(PathBuf::from("/home/me").join(".vramorama")));
        assert_eq!(dir_from(None, None, None), None);
    }

    #[test]
    fn overrun_victim_picks_the_newer_lease_when_tight() {
        let mut a = lease("a", State::Admitted, 5500, 1.0);
        let mut b = lease("b", State::Admitted, 3500, 2.0);
        a.admitted_at = Some(10.0);
        b.admitted_at = Some(20.0);
        let usage = HashMap::from([("a".to_string(), 8042u64), ("b".to_string(), 6341u64)]);
        // Two overrunning hogs on a tight 16 GiB card -> pick the 2nd (newer) admitted lease `b`.
        let v = overrun_victim(&[a.clone(), b.clone()], &usage, 16003, 14388, 512, 512, 1536).unwrap();
        assert_eq!(v.id, "b");
        assert_eq!(v.used_mib, 6341);
        assert_eq!(v.over_mib, 2841);
        // If there is plenty of free VRAM left, do not preempt.
        assert_eq!(overrun_victim(&[a.clone(), b.clone()], &usage, 24000, 14388, 512, 512, 1536), None);
        // Single admitted lease overrunning -> no 2nd lease to push back.
        assert_eq!(overrun_victim(&[a.clone()], &usage, 16003, 14388, 512, 512, 1536), None);
        // If only the 1st lease overran while the 2nd stayed inside its lease, still evict the 2nd to clear the card.
        let usage_first_only = HashMap::from([("a".to_string(), 11500u64), ("b".to_string(), 3000u64)]);
        let v2 = overrun_victim(&[a, b], &usage_first_only, 16003, 14500, 512, 512, 1536).unwrap();
        assert_eq!(v2.id, "b");
    }

    #[test]
    fn ledger_files() {
        let root = std::env::temp_dir().join(format!("vramorama-ledger-{}", std::process::id()));
        let a = lease("aaaaaaaa", State::Waiting, 100, 2.0);
        let b = lease("bbbbbbbb", State::Admitted, 200, 1.0);
        write(&root, &a).unwrap();
        write(&root, &b).unwrap();
        std::fs::write(leases_dir(&root).join("junk.json"), "{not json").unwrap();
        let got = read_all(&root);
        assert_eq!(got.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(), ["bbbbbbbb", "aaaaaaaa"]);
        remove(&root, "bbbbbbbb");
        assert_eq!(read_all(&root).len(), 1);
        std::fs::remove_dir_all(&root).ok();
        let id = new_id();
        assert_eq!(id.len(), 8);
        assert_ne!(id, new_id());
    }
}
