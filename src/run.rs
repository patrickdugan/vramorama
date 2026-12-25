//! `vramorama run` and `vramorama leases`: wait for a VRAM lease, then start the job tagged with it.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::admit;
use crate::gpu::{self, Sampler};
use crate::ledger::{self, LEASE_VAR, Lease, State};
use crate::owner::{LABEL_VAR, Owner};
use crate::parse::{base64, duration, ellipsize, join_args, thousands};
use crate::power::{Cap, CapTracker, PowerState};
use crate::procs;
use crate::scan::Scanner;

const MIB: u64 = 1 << 20;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SHARING_VIOLATION: i32 = 32;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
const POLL: Duration = Duration::from_secs(2);
/// Pause before a supervised job is started again, so a reset card can settle.
const RESTART_COOLDOWN_SECS: u64 = 60;
/// How long a restart waits for the card to be clear (no power cap, spill or commit pressure) before giving
/// up. Generous on purpose: a lease that has given up its reservation costs the others nothing.
const RESTART_MAX_WAIT: Duration = Duration::from_secs(6 * 3600);
/// A job that is down keeps its reserved memory this long; after that the reservation is given up, so a
/// long wait for a power cap does not hold a scarce card idle, and the job queues again like anyone else.
const HOLD_RESERVATION: Duration = Duration::from_secs(300);

pub struct RunOpts {
    pub vram_mib: u64,
    pub owner: Option<String>,
    pub detach: bool,
    pub out: Option<String>,
    pub wait_secs: Option<f64>,
    pub settle_secs: f64,
    pub headroom_mib: u64,
    pub adapter: Option<String>,
    pub quiet: bool,
    /// Never let a request go ahead of an earlier one (no backfill).
    pub strict_fifo: bool,
    /// Do not admit while the system commit charge is at or above this percentage of its limit (0: no limit).
    pub max_commit_pct: u32,
    /// Do not admit while available system commit is below this many MiB (0: no limit).
    pub min_avail_commit_mib: u64,
    /// Do not admit while free physical RAM is below this many MiB (0: no limit).
    pub min_free_ram_mib: u64,
    /// What the running job asks of the power manager (see `sys::KeepAwake`).
    pub awake: crate::sys::Awake,
    /// Leave processes the job left behind running, and do not tie the job's lifetime to this process.
    pub keep_tree: bool,
    /// Opt-in supervision of the job this process starts (restart, power guard, VRAM enforcement).
    pub policy: crate::guard::Policy,
    /// Work that must unload before this lease is considered (`--after`), and for how long it must stay
    /// unloaded (`--after-quiet`).
    pub after: Vec<crate::after::Target>,
    pub after_quiet_secs: f64,
    /// How long the lease stays pending once its grace period is over (`--pending-secs`).
    pub pending_secs: f64,
    pub argv: Vec<String>,
}

/// The ledger lock: the lock file opened with no sharing, so a second opener gets a sharing
/// violation. Windows releases it when the handle closes, including when the holder crashes.
struct Lock(#[allow(dead_code)] File);

fn lock(root: &Path) -> Result<Lock, String> {
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let path = root.join("ledger.lock");
    let start = Instant::now();
    loop {
        match OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0).open(&path) {
            Ok(f) => return Ok(Lock(f)),
            Err(e)
                if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) && start.elapsed() < Duration::from_secs(30) =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
}

struct Card {
    luid: u64,
    name: String,
    total_mib: u64,
}

/// The adapter to budget: the one whose name contains `want`, else the one with the most
/// dedicated memory.
fn pick_card(want: Option<&str>) -> Result<Card, String> {
    let mut list: Vec<_> = gpu::adapters().into_iter().filter(|a| !a.software && a.dedicated > 0).collect();
    if let Some(w) = want {
        let w = w.to_ascii_lowercase();
        list.retain(|a| a.name.to_ascii_lowercase().contains(&w));
    }
    let a = list.into_iter().max_by_key(|a| a.dedicated).ok_or("no matching GPU adapter")?;
    Ok(Card { luid: a.luid, name: a.name, total_mib: a.dedicated / MIB })
}

/// Memory in use on the card, how much of it each lease's processes hold, how much processes
/// started without a lease hold, and which processes have spilled into system memory.
struct View {
    used_mib: u64,
    by_lease: HashMap<String, u64>,
    /// The highest GPU compute percent seen this look across each lease's own processes (`--guard-idle`).
    /// Absent for a lease none of whose rows reported a percent.
    by_lease_util: HashMap<String, f64>,
    unleased_mib: u64,
    unleased_procs: usize,
    spills: Vec<(u32, u64)>,
    /// Each process on the card: (pid, MiB), for the thrash detector.
    procs: Vec<(u32, u64)>,
    /// Board power and limits from NVML, for an NVIDIA card.
    power: Option<crate::power::PowerState>,
    /// System commit charge and its limit, in MiB.
    commit: Option<(u64, u64)>,
    /// Free physical RAM, in MiB.
    ram_avail_mib: Option<u64>,
    /// Every process holding memory on the card except the agents' own, for `--after`.
    holders: Vec<crate::after::Holder>,
}

fn observe(sampler: &mut Sampler, scanner: &mut Scanner, card: &Card) -> View {
    let sample = sampler.sample();
    let table = procs::snapshot();
    let mut by_lease = HashMap::new();
    let mut by_lease_util: HashMap<String, f64> = HashMap::new();
    let (mut unleased_mib, mut unleased_procs) = (0, 0);
    let rows = scanner.rows(&sample, &table, &[card.luid], 1);
    for r in &rows {
        match &r.owner.lease {
            Some(id) => {
                *by_lease.entry(id.clone()).or_insert(0) += r.mib;
                if let Some(u) = r.util {
                    let e = by_lease_util.entry(id.clone()).or_insert(0.0);
                    if u > *e {
                        *e = u;
                    }
                }
            }
            // Desktop programs hold a little everywhere; count what looks like a job.
            None if r.mib >= 256 => {
                unleased_mib += r.mib;
                unleased_procs += 1;
            }
            None => {}
        }
    }
    let adapter = gpu::Adapter {
        luid: card.luid,
        name: card.name.clone(),
        vendor: 0,
        dedicated: card.total_mib * MIB,
        software: false,
    };
    let sys_mem = procs::system_memory();
    View {
        used_mib: sample.adapter_used.get(&card.luid).copied().unwrap_or(0) / MIB,
        by_lease,
        by_lease_util,
        unleased_mib,
        unleased_procs,
        spills: crate::scan::spills(&adapter, &sample, &rows),
        procs: rows.iter().map(|r| (r.pid, r.mib)).collect(),
        power: if card.name.to_ascii_lowercase().contains("nvidia") {
            crate::nvml::pick(crate::nvml::read(), Some("nvidia"))
        } else {
            None
        },
        commit: sys_mem.map(|m| (m.commit_limit.saturating_sub(m.commit_avail) / MIB, m.commit_limit / MIB)),
        ram_avail_mib: sys_mem.map(|m| m.avail / MIB),
        holders: rows
            .iter()
            .filter(|r| !r.agent_proc)
            .map(|r| crate::after::Holder { pid: r.pid, mib: r.mib, owner: r.owner.clone(), cwd: r.cwd.clone() })
            .collect(),
    }
}

/// The process is running and is the one recorded (not a recycled pid). Unknown counts as yes,
/// which keeps a reservation rather than dropping it.
fn same_process(pid: u32, started: Option<u64>) -> bool {
    if procs::alive(pid, None) == Some(false) {
        return false;
    }
    match (started, procs::created(pid)) {
        (Some(want), Some(got)) => want == got,
        _ => true,
    }
}

/// A lease lives while its job runs, while any process tagged with it holds memory, and, before
/// the job starts, while the `run` process waiting for it is alive.
fn live(l: &Lease, by_lease: &HashMap<String, u64>) -> bool {
    if by_lease.get(&l.id).copied().unwrap_or(0) > 0 {
        return true;
    }
    match l.job_pid {
        Some(pid) => same_process(pid, l.job_started),
        None => same_process(l.runner_pid, l.runner_started),
    }
}

/// The live leases, read without the lock and without changing the ledger (for display).
pub fn live_leases(by_lease: &HashMap<String, u64>) -> Vec<Lease> {
    let mine = ledger::dir().map(|root| ledger::read_all(&root).into_iter().filter(|l| live(l, by_lease)).collect());
    with_legacy(mine.unwrap_or_default(), by_lease)
}

/// The tags of the agent session that asked for a lease, read from the `run` process or the job
/// (both inherited the requester's environment).
pub fn lease_owner(l: &Lease) -> Option<Owner> {
    [Some((l.runner_pid, l.runner_started)), l.job_pid.map(|p| (p, l.job_started))].into_iter().flatten().find_map(
        |(pid, started)| {
            let d = procs::details(pid);
            let o = d.env.as_deref().map(Owner::from_env)?;
            ((started.is_none() || d.created == started) && o.session().is_some()).then_some(o)
        },
    )
}

/// The agent session that asked for a lease. Leases from before 0.6 do not record it.
pub fn lease_session(l: &Lease) -> Option<String> {
    l.session.clone().or_else(|| lease_owner(l).and_then(|o| o.agent_session_key()))
}

/// Live leases of the pre-0.6 ledger (see `ledger::legacy_dir`): read, never written or pruned.
pub fn legacy_leases(by_lease: &HashMap<String, u64>) -> Vec<Lease> {
    ledger::legacy_dir()
        .map(|old| ledger::read_all(&old).into_iter().filter(|l| live(l, by_lease)).collect())
        .unwrap_or_default()
}

/// `leases` plus the live leases of the pre-0.6 ledger, oldest first.
fn with_legacy(mut leases: Vec<Lease>, by_lease: &HashMap<String, u64>) -> Vec<Lease> {
    for l in legacy_leases(by_lease) {
        if !leases.iter().any(|m| m.id == l.id) {
            leases.push(l);
        }
    }
    leases.sort_by(|a, b| a.created.total_cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    leases
}

/// Drop dead leases from the ledger, and add the live ones of the pre-0.6 ledger. Call with the
/// lock held.
fn prune(root: &Path, by_lease: &HashMap<String, u64>) -> Vec<Lease> {
    let (keep, dead): (Vec<Lease>, Vec<Lease>) = ledger::read_all(root).into_iter().partition(|l| live(l, by_lease));
    for l in dead {
        ledger::remove(root, &l.id);
    }
    with_legacy(keep, by_lease)
}

/// The pending leases a waiting line names as holding memory back (empty when there are none). Minutes,
/// so the line changes once a minute at most.
fn pending_note(leases: &[Lease], by_lease: &HashMap<String, u64>, now: f64) -> String {
    let list: Vec<String> = ledger::pending(leases, by_lease, now)
        .into_iter()
        .map(|(id, mib, min)| format!("{id} ({} MiB, up to {min} min left)", thousands(mib)))
        .collect();
    if list.is_empty() {
        return String::new();
    }
    format!(
        "; pending, still reserved in full: {} (its processes are not attributed to it: `vramorama tag LEASE PID` or `renew LEASE` keeps it, else it falls off)",
        list.join(", ")
    )
}

/// Logs, once, each lease whose reservation has fallen off since the last check. Called by waiting `run`s
/// with the ledger locked; the mark in the lease file keeps the others from logging it again.
fn log_lapses(root: &Path, leases: &[Lease], by_lease: &HashMap<String, u64>, now: f64, quiet: bool) {
    for l in leases.iter().filter(|l| !l.lapse_logged && ledger::reservation_lapsed(l, now)) {
        // Leases of the old ledger are shown here but never written.
        if !ledger::leases_dir(root).join(format!("{}.json", l.id)).exists() {
            continue;
        }
        let mut marked = l.clone();
        marked.lapse_logged = true;
        if ledger::write(root, &marked).is_ok() && !quiet {
            let held = by_lease.get(&l.id).copied().unwrap_or(0);
            let pending = l.pending_secs.unwrap_or(ledger::PENDING_SECS);
            eprintln!(
                "vramorama: {} lease {} no longer reserves its {} MiB: {} then {} s pending with no tag or renewal; it is charged for the {} MiB its tagged processes hold",
                crate::sys::fmt_local_secs(now),
                l.id,
                thousands(l.vram_mib),
                duration(ledger::RESERVE_GRACE_SECS),
                pending,
                thousands(held)
            );
        }
    }
}

/// Gives each process that `vramorama tag` attributed to a lease (and still is the process it was
/// when tagged) that lease, as if it had inherited the tag. How WSL's `vmwp.exe` gets counted.
pub fn attribute_tagged(rows: &mut [crate::scan::Row]) {
    let Some(root) = ledger::dir() else { return };
    let mut by_pid: HashMap<u32, (String, Option<u64>)> = HashMap::new();
    for l in ledger::read_all(&root).into_iter().filter(|l| !l.tagged.is_empty()) {
        for (pid, started) in &l.tagged {
            by_pid.insert(*pid, (l.id.clone(), *started));
        }
    }
    for r in rows.iter_mut().filter(|r| r.owner.lease.is_none()) {
        if let Some((id, started)) = by_pid.get(&r.pid) {
            if started.is_none_or(|s| procs::created(r.pid) == Some(s)) {
                r.owner.lease = Some(id.clone());
            }
        }
    }
}

/// `vramorama renew LEASE` and `vramorama tag LEASE PID...`: restart the lease's grace period, and for
/// `tag` attribute the processes (WSL's `vmwp.exe`, a server started outside the job) so the memory they
/// hold counts as the lease's own. Allowed from the lease's own job, its asking session or owner, or with
/// `--force`; the ledger records no other identity.
pub fn renew(lease: &str, pids: &[u32], force: bool) -> Result<(), String> {
    let root =
        ledger::dir().ok_or("cannot find your profile folder (USERPROFILE) for the ledger; set VRAMORAMA_HOME")?;
    let env: Vec<(String, String)> = std::env::vars().collect();
    let me = Owner::from_env(&env);
    let now = unix_now();
    // A process that cannot be opened (WSL's vmwp.exe runs elevated: access denied) has no creation time to
    // record, so it is accepted when it holds memory on the card, the same list `ps` shows. Its tag then
    // matches by pid alone, which a recycled pid could fool; `attribute_tagged` only applies it to a
    // process that holds GPU memory.
    let view = pick_card(None).and_then(|card| Ok(observe(&mut Sampler::open()?, &mut Scanner::default(), &card)));
    let mut started: Vec<(u32, Option<u64>)> = Vec::new();
    for &pid in pids {
        let created = procs::created(pid);
        if created.is_none() && !view.as_ref().is_ok_and(|v| v.procs.iter().any(|(p, _)| *p == pid)) {
            return Err(format!("no process {pid} is running or holding memory on the card"));
        }
        started.push((pid, created));
    }
    let (l, before) = {
        let _l = lock(&root)?;
        let mut l = ledger::read_all(&root)
            .into_iter()
            .find(|l| l.id.eq_ignore_ascii_case(lease))
            .ok_or(format!("no lease {lease}; `vramorama leases` lists them"))?;
        if l.state != State::Admitted {
            return Err(format!("lease {} is still waiting; there is no reservation to renew yet", l.id));
        }
        let own = me.lease.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(&l.id));
        let asker = l.session.is_some() && me.agent_session_key() == l.session;
        let owner = l.owner.is_some() && me.key() == l.owner;
        if !(force || own || asker || owner) {
            return Err(format!(
                "lease {} belongs to {}; only its job, that session or that owner may renew it (--force overrides)",
                l.id,
                l.session.as_deref().or(l.owner.as_deref()).unwrap_or("another job")
            ));
        }
        let before = ledger::reservation(&l, now);
        for &(pid, t) in &started {
            l.tagged.retain(|(p, _)| *p != pid);
            l.tagged.push((pid, t));
        }
        l.renewed_at = Some(now);
        l.lapse_logged = false;
        ledger::write(&root, &l)?;
        (l, before)
    };
    if before == ledger::Reservation::Lapsed {
        println!(
            "lease {} had already fallen off; it reserves its {} MiB again from now (anything admitted since is already on the card)",
            l.id,
            thousands(l.vram_mib)
        );
    }
    println!(
        "lease {} reserved in full for {} more, then pending for {}",
        l.id,
        duration(ledger::RESERVE_GRACE_SECS),
        duration(l.pending_secs.unwrap_or(ledger::PENDING_SECS))
    );
    if !started.is_empty() {
        // What the tagged processes hold on the card now, so a wrong pid shows at once.
        for (pid, t) in &started {
            if t.is_none() {
                println!("  pid {pid} cannot be opened (access denied): matched by pid alone, without a creation time");
            }
            match &view {
                Ok(v) => {
                    let mib: u64 = v.procs.iter().filter(|(p, _)| p == pid).map(|(_, m)| m).sum();
                    println!(
                        "  pid {pid} attributed: holds {} MiB on the card now{}",
                        thousands(mib),
                        if mib == 0 { " (nothing yet; it counts once it does)" } else { "" }
                    );
                }
                Err(_) => println!("  pid {pid} attributed"),
            }
        }
    }
    Ok(())
}

fn unix_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Follows the card's power cap from one check to the next for a lease: logs each change (capped to
/// not capped and back) with the time, the NVML reading and what prompted the check; logs the Windows
/// power events that cut a wait short; and notices when the machine slept between two checks.
struct PowerLog {
    lease: String,
    quiet: bool,
    cap: CapTracker,
    last_check: Option<f64>,
    /// The planned time between the last check and the next.
    interval: Duration,
    /// What prompted the next check, for the log.
    why: String,
}

impl PowerLog {
    fn new(lease: &str, quiet: bool) -> PowerLog {
        PowerLog {
            lease: lease.to_string(),
            quiet,
            cap: CapTracker::default(),
            last_check: None,
            interval: POLL,
            why: "the first check".into(),
        }
    }

    /// After each fresh reading.
    fn check(&mut self, power: Option<&PowerState>, now: f64) {
        if let Some(gap) = admit::gap(self.last_check, now, self.interval.as_secs_f64()) {
            self.why = format!("a {} gap since the previous check", duration(gap));
            if !self.quiet {
                eprintln!(
                    "vramorama: {} lease {}: {} since the previous check (the machine slept or this process was suspended); checking the card again now",
                    crate::sys::fmt_local_secs(now),
                    self.lease,
                    duration(gap)
                );
            }
        }
        self.last_check = Some(now);
        let change = self.cap.update(now, Cap::of(power));
        if let Some(line) = crate::power::change_line(change, power, &self.why).filter(|_| !self.quiet) {
            let at = power.map_or(now, |p| p.read_at);
            eprintln!("vramorama: {} lease {}: {line}", crate::sys::fmt_local_secs(at), self.lease);
        }
    }

    /// Wait `d` before the next check, or less when Windows reports a power event.
    fn pause(&mut self, d: Duration) {
        self.interval = d;
        let events = crate::powerwatch::wait(d);
        if events.is_empty() {
            self.why = "the regular check".into();
            return;
        }
        let list: Vec<&str> = events.iter().map(|e| e.what.as_str()).collect();
        self.why = format!("Windows: {}", list.join(", "));
        if !self.quiet {
            for e in &events {
                eprintln!(
                    "vramorama: {} lease {}: Windows reports {}; checking the card again now",
                    crate::sys::fmt_local_secs(e.at),
                    self.lease,
                    e.what
                );
            }
        }
    }

    /// After a deliberate wait that did not go through `pause` (the restart cool-down), so it does
    /// not read as sleep.
    fn after_pause(&mut self) {
        self.last_check = None;
        self.why = "the end of the restart cool-down".into();
    }
}

/// Returns the job's exit code (attached), or 0 once a detached job has started.
pub fn run(o: &RunOpts) -> Result<i32, String> {
    let root =
        ledger::dir().ok_or("cannot find your profile folder (USERPROFILE) for the ledger; set VRAMORAMA_HOME")?;
    let card = pick_card(o.adapter.as_deref())?;
    if o.vram_mib + o.headroom_mib > card.total_mib {
        return Err(format!(
            "{} MiB plus {} MiB headroom can never fit on {} ({} MiB)",
            thousands(o.vram_mib),
            thousands(o.headroom_mib),
            card.name,
            thousands(card.total_mib)
        ));
    }
    let env: Vec<(String, String)> = std::env::vars().collect();
    let tags = Owner::from_env(&env);
    let me_pid = std::process::id();
    let mut me = Lease {
        id: ledger::new_id(),
        state: State::Waiting,
        vram_mib: o.vram_mib,
        owner: o.owner.clone().or_else(|| tags.key()),
        session: tags.agent_session_key(),
        cmd: join_args(&o.argv),
        cwd: std::env::current_dir().ok().map(|p| p.display().to_string()),
        runner_pid: me_pid,
        runner_started: procs::created(me_pid),
        job_pid: None,
        job_started: None,
        created: unix_now(),
        admitted_at: None,
        after: o.after.iter().map(crate::after::Target::label).collect(),
        // Deferred until the first check shows its --after work unloaded.
        deferred: !o.after.is_empty(),
        renewed_at: None,
        pending_secs: Some(o.pending_secs),
        tagged: Vec::new(),
        lapse_logged: false,
        requeue_requested: false,
    };
    let mut sampler = Sampler::open()?;
    let mut scanner = Scanner::default();
    {
        let _l = lock(&root)?;
        ledger::write_keep(&root, &me)?;
    }

    let start = Instant::now();
    // When the request first fitted, and the committed memory (in use plus reservations) then.
    let mut fits_since: Option<(Instant, u64)> = None;
    let mut notes = admit::NoteLog::default();
    let mut plog = PowerLog::new(&me.id, o.quiet);
    // Windows power events cut the wait between checks short. Kept while `run` still checks the card.
    let watch = crate::powerwatch::Watch::start();
    if watch.subscriptions() == 0 && !o.quiet {
        eprintln!("vramorama: lease {}: no Windows power notifications here; the card is checked every 2 s", me.id);
    }
    let mut thrash = crate::thrash::Detector::new(60.0);
    let mut after_gate = crate::after::AfterGate::default();
    let mut after_reported = o.after.is_empty();
    loop {
        let view = observe(&mut sampler, &mut scanner, &card);
        if !after_reported && !o.quiet {
            // Once, so a typo in a target shows at the start of the log rather than as a silent no-op.
            for t in &o.after {
                let held: Vec<&crate::after::Holder> = view.holders.iter().filter(|h| t.matches(h)).collect();
                let what = if held.is_empty() {
                    "nothing on the card matches it now".to_string()
                } else {
                    format!(
                        "{} MiB in pid {}",
                        thousands(held.iter().map(|h| h.mib).sum()),
                        held.iter().map(|h| h.pid.to_string()).collect::<Vec<_>>().join(", ")
                    )
                };
                eprintln!("vramorama: lease {} --after {}: {what}", me.id, t.label());
            }
        }
        after_reported = true;
        let read_at = unix_now();
        plog.check(view.power.as_ref(), read_at);
        thrash.push(
            card.luid,
            unix_now(),
            view.used_mib,
            card.total_mib,
            view.procs.iter().map(|&(p, m)| (p, m, None)),
        );
        let thrashing = thrash.check(card.luid);
        let waiting = {
            let _l = lock(&root)?;
            let leases = prune(&root, &view.by_lease);
            if !leases.iter().any(|l| l.id == me.id) {
                ledger::write_keep(&root, &me)?; // removed by hand; put the request back
            }
            log_lapses(&root, &leases, &view.by_lease, unix_now(), o.quiet);
            let outstanding = ledger::outstanding(&leases, &view.by_lease, unix_now());
            let avail = ledger::available(card.total_mib, view.used_mib, outstanding, o.headroom_mib);
            let committed = view.used_mib + outstanding;
            let admissible = if o.strict_fifo {
                ledger::may_admit(&me, &leases, avail)
            } else {
                ledger::may_admit_backfill(&me, &leases, avail, card.total_mib.saturating_sub(o.headroom_mib))
            };
            // Spill, thrash, a power cap and the commit charge each stop admission; all that apply are named,
            // and so is this request's own wait behind them.
            let blockers = admit::blockers_with_ram_limits(
                &view.spills,
                thrashing.as_ref(),
                view.power.as_ref(),
                view.commit,
                o.max_commit_pct,
                o.min_avail_commit_mib,
                view.ram_avail_mib,
                o.min_free_ram_mib,
            );
            // --after work that has not unloaded (or not stayed unloaded long enough) holds this lease back
            // before memory is even considered; the ledger marks it deferred so later requests can backfill.
            let after_note = if o.after.is_empty() {
                None
            } else {
                let open: Vec<String> = leases.iter().filter(|l| l.id != me.id).map(|l| l.id.clone()).collect();
                let loaded = crate::after::loaded(&o.after, &view.holders, &open);
                crate::after::note(&after_gate.update(loaded, read_at, o.after_quiet_secs), o.after_quiet_secs)
            };
            if me.deferred != after_note.is_some() {
                me.deferred = after_note.is_some();
                ledger::write_keep(&root, &me)?;
            }
            let then =
                (!admissible).then(|| admit::then_waiting(o.vram_mib, avail, ledger::queue_position(&me, &leases)));
            if let Some(after_note) = after_note {
                fits_since = None;
                Some(match admit::blocked_note(&blockers, None) {
                    Some(b) => format!("{after_note}; also {b}"),
                    None => after_note,
                })
            } else if let Some(note) = admit::blocked_note(&blockers, then.as_deref()) {
                fits_since = None;
                Some(note)
            } else if admissible {
                let (since, base) = *fits_since.get_or_insert_with(|| (Instant::now(), committed));
                if ledger::still_growing(base, committed) {
                    // Something is still allocating, most likely a job started without a lease.
                    fits_since = Some((Instant::now(), committed));
                    Some(format!(
                        "memory in use is still growing (+{} MiB since it first fitted); waiting for it to settle",
                        thousands(committed - base)
                    ))
                } else if since.elapsed().as_secs_f64() >= o.settle_secs {
                    me.state = State::Admitted;
                    me.admitted_at = Some(unix_now());
                    ledger::write_keep(&root, &me)?;
                    let ahead = ledger::jumped(&me, &leases);
                    if !ahead.is_empty() && !o.quiet {
                        eprintln!(
                            "vramorama: lease {} goes ahead of {} earlier request(s) ({}) that cannot start yet and still fit after it",
                            me.id,
                            ahead.len(),
                            ahead.join(", ")
                        );
                    }
                    None
                } else {
                    if committed < base {
                        fits_since = Some((since, committed)); // memory freed: measure growth from here
                    }
                    Some(format!(
                        "{} MiB free; confirming it stays free and stops growing for {}s",
                        thousands(avail.max(0) as u64),
                        o.settle_secs
                    ))
                }
            } else {
                fits_since = None;
                let ahead = ledger::queue_position(&me, &leases);
                Some(format!(
                    "{} MiB available ({} in use, {} reserved by running jobs, {} headroom){}{}",
                    thousands(avail.max(0) as u64),
                    thousands(view.used_mib),
                    thousands(outstanding),
                    thousands(o.headroom_mib),
                    if ahead > 0 { format!("; {ahead} earlier request(s) queued") } else { String::new() },
                    pending_note(&leases, &view.by_lease, unix_now())
                ))
            }
        };
        let Some(note) = waiting else { break };
        // Printed when it changes and again every minute, with the time of the readings behind it.
        if !o.quiet && notes.due(&note, read_at) {
            eprintln!(
                "vramorama: lease {} waits for {} MiB on {} (as of {}): {note}",
                me.id,
                thousands(o.vram_mib),
                card.name,
                crate::sys::fmt_clock(read_at)
            );
        }
        if o.wait_secs.is_some_and(|w| start.elapsed().as_secs_f64() > w) {
            let _l = lock(&root)?;
            ledger::remove(&root, &me.id);
            return Err(format!(
                "gave up after waiting {}s for {} MiB",
                o.wait_secs.unwrap_or(0.0),
                thousands(o.vram_mib)
            ));
        }
        plog.pause(POLL);
    }
    // Only a supervised job is checked from here on; for anything else the subscriptions can end now.
    if o.detach || !o.policy.supervised() {
        drop(watch);
    }
    if !o.quiet {
        eprintln!(
            "vramorama: lease {} admitted after {}; starting {}",
            me.id,
            duration(start.elapsed().as_secs_f64()),
            me.cmd
        );
    }

    // From admission to the end of the job (including restarts), keep the machine from idling into Modern
    // Standby. A detached job outlives this process, so this cannot cover it. Dropped on every exit path.
    let _awake = (!o.detach).then(|| crate::sys::KeepAwake::hold(o.awake));
    if !o.detach && !o.quiet && o.awake != crate::sys::Awake::Off {
        eprintln!(
            "vramorama: holding the machine {} while the job runs (no setting changes; --no-keep-awake opts out)",
            if o.awake == crate::sys::Awake::System { "awake" } else { "awake with the screen on" }
        );
    }
    let mut tags = vec![(LEASE_VAR, me.id.clone())];
    if let Some(owner) = &o.owner {
        tags.push((LABEL_VAR, owner.clone()));
    }
    let mut cmd = job_command(o, &tags);
    let started = if o.detach {
        detach(&mut cmd, &o.argv, o.out.as_deref(), &tags)
    } else {
        cmd.spawn().map(Started::Attached).map_err(|e| e.to_string())
    };
    let started = match started {
        Ok(s) => s,
        Err(e) => {
            let _l = lock(&root)?;
            ledger::remove(&root, &me.id);
            return Err(format!("could not start {}: {e}", o.argv[0]));
        }
    };
    let pid = match &started {
        Started::Attached(c) => c.id(),
        Started::Detached { pid, .. } => *pid,
    };
    me.job_pid = Some(pid);
    me.job_started = procs::created(pid);
    {
        let _l = lock(&root)?;
        ledger::write_keep(&root, &me)?;
    }
    match started {
        Started::Detached { pid, how } => {
            println!("lease {} pid {pid} ({how})", me.id);
            Ok(0)
        }
        Started::Attached(child) => {
            let tree = tree_for(&child, o);
            let code = supervise(&root, &mut me, o, &card, &tags, child, tree, &mut sampler, &mut scanner, &mut plog)?;
            let _l = lock(&root)?;
            ledger::remove(&root, &me.id);
            Ok(code)
        }
    }
}

/// A kill-on-close Job Object around an attached job, unless `--keep-tree` asks for none.
fn tree_for(child: &Child, o: &RunOpts) -> Option<crate::jobtree::JobTree> {
    if o.keep_tree { None } else { crate::jobtree::JobTree::attach(child) }
}

fn job_command(o: &RunOpts, tags: &[(&str, String)]) -> Command {
    let mut cmd = Command::new(&o.argv[0]);
    cmd.args(&o.argv[1..]).envs(tags.iter().map(|(k, v)| (*k, v.as_str())));
    cmd
}

/// Stop a process and everything it started. Only ever called on a job this process launched.
fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output();
}

/// Sum `(private_ws_mib, commit_mib)` across `root_pid` and its live descendants.
/// Private working set matches Task Manager's "Memory" column; commit counts against the
/// Windows commit limit (RAM + pagefile). Returns `None` when the root process cannot be
/// found in `mem`, so `--enforce-ram` never fires on missing telemetry.
fn tree_ram_mib(
    root_pid: u32,
    table: &HashMap<u32, procs::Entry>,
    mem: &HashMap<u32, procs::Mem>,
) -> Option<(u64, u64)> {
    let root = mem.get(&root_pid)?;
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, e) in table {
        if pid != 0 && e.ppid != 0 && e.ppid != pid {
            children.entry(e.ppid).or_default().push(pid);
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![(root_pid, root.created)];
    seen.insert(root_pid);
    let mut ws_bytes: u64 = 0;
    let mut commit_bytes: u64 = 0;
    while let Some((pid, created)) = stack.pop() {
        let Some(m) = mem.get(&pid) else { continue };
        ws_bytes = ws_bytes.saturating_add(m.private_ws);
        commit_bytes = commit_bytes.saturating_add(m.commit);
        if let Some(kids) = children.get(&pid) {
            for &kid in kids {
                if !seen.insert(kid) {
                    continue;
                }
                // Guard against PID reuse: a genuine child cannot predate its parent.
                let Some(km) = mem.get(&kid) else { continue };
                if created != 0 && km.created != 0 && km.created < created {
                    continue;
                }
                stack.push((kid, km.created));
            }
        }
    }
    Some((ws_bytes / MIB, commit_bytes / MIB))
}

fn job_tree_ram_mib(root_pid: u32) -> Option<(u64, u64)> {
    let table = procs::snapshot();
    let mem = procs::memory();
    tree_ram_mib(root_pid, &table, &mem)
}

/// Take this lease's place in the queue again after it gave up its reservation while its job was down: the
/// same test `run` applies at admission, without the settle wait (the card has been clear for a long
/// stretch by now). None: admitted again. Some(why): not yet.
fn readmit(root: &Path, me: &mut Lease, o: &RunOpts, card: &Card, view: &View) -> Result<Option<String>, String> {
    let _l = lock(root)?;
    let leases = prune(root, &view.by_lease);
    if !leases.iter().any(|l| l.id == me.id) {
        ledger::write_keep(root, me)?; // removed by hand; put the request back
    }
    let blockers = admit::blockers_with_ram_limits(
        &view.spills,
        None,
        view.power.as_ref(),
        view.commit,
        o.max_commit_pct,
        o.min_avail_commit_mib,
        view.ram_avail_mib,
        o.min_free_ram_mib,
    );
    let outstanding = ledger::outstanding(&leases, &view.by_lease, unix_now());
    let avail = ledger::available(card.total_mib, view.used_mib, outstanding, o.headroom_mib);
    let admissible = if o.strict_fifo {
        ledger::may_admit(me, &leases, avail)
    } else {
        ledger::may_admit_backfill(me, &leases, avail, card.total_mib.saturating_sub(o.headroom_mib))
    };
    let then = (!admissible).then(|| admit::then_waiting(o.vram_mib, avail, ledger::queue_position(me, &leases)));
    if let Some(note) = admit::blocked_note(&blockers, then.as_deref()) {
        return Ok(Some(note));
    }
    if !admissible {
        return Ok(Some(admit::then_waiting(o.vram_mib, avail, ledger::queue_position(me, &leases))));
    }
    me.state = State::Admitted;
    me.admitted_at = Some(unix_now());
    ledger::write_keep(root, me)?;
    Ok(None)
}

/// Wait for the job. Unsupervised, that is all. With `--restart`, `--guard-power`, `--guard-ram`,
/// `--enforce-vram`, `--enforce-ram` or `--guard-idle` it also watches the card and host RAM every
/// few seconds, stops the job when asked to, and starts it again after a GPU reset, a power-guard
/// stop or a RAM-guard stop. Returns the exit code of the last run.
#[allow(clippy::too_many_arguments)]
fn supervise(
    root: &Path,
    me: &mut Lease,
    o: &RunOpts,
    card: &Card,
    tags: &[(&str, String)],
    mut child: Child,
    mut tree: Option<crate::jobtree::JobTree>,
    sampler: &mut Sampler,
    scanner: &mut Scanner,
    plog: &mut PowerLog,
) -> Result<i32, String> {
    use crate::guard::{Backoff, ClearGate, Ended, IDLE_UTIL_PCT, Verdict, Watch, should_restart};
    let policy = &o.policy;
    if !policy.supervised() {
        let code = child.wait().map_err(|e| e.to_string())?.code().unwrap_or(1);
        if let Some(t) = tree.take() {
            t.release(o.quiet);
        }
        return Ok(code);
    }
    let mut restarts_left = policy.restarts;
    let mut backoff = Backoff::default();
    loop {
        let started_at = unix_now();
        let mut watch = Watch::default();
        let mut stopped: Option<Ended> = None;
        let code = loop {
            if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
                break st.code().unwrap_or(1);
            }
            let view = observe(sampler, scanner, card);
            plog.check(view.power.as_ref(), unix_now());
            let capped = view.power.as_ref().is_some_and(|p| p.capped());
            let used = view.by_lease.get(&me.id).copied().unwrap_or(0);
            let util = view.by_lease_util.get(&me.id).copied();
            if stopped.is_none() {
                // Check if `vramorama preempt` requested this lease to step aside and re-queue.
                let req = ledger::read_all(root).into_iter().any(|l| l.id == me.id && l.requeue_requested);
                if req {
                    eprintln!(
                        "vramorama: lease {} yields the card (requeue requested; observed {} MiB vs leased {} MiB)",
                        me.id,
                        thousands(used),
                        thousands(me.vram_mib)
                    );
                    me.vram_mib = me.vram_mib.max(used);
                    me.state = State::Waiting;
                    me.admitted_at = None;
                    me.job_pid = None;
                    me.job_started = None;
                    me.renewed_at = None;
                    me.lapse_logged = false;
                    me.requeue_requested = false;
                    if let Ok(_l) = lock(root) {
                        let _ = ledger::write(root, me);
                    }
                    kill_tree(child.id());
                    let _ = child.wait();
                    if let Some(t) = tree.take() {
                        t.release(o.quiet);
                    }
                    loop {
                        let v2 = observe(sampler, scanner, card);
                        if readmit(root, me, o, card, &v2)?.is_none() {
                            break;
                        }
                        plog.pause(POLL);
                    }
                    child = job_command(o, tags).spawn().map_err(|e| format!("could not restart {}: {e}", o.argv[0]))?;
                    tree = tree_for(&child, o);
                    me.job_pid = Some(child.id());
                    me.job_started = procs::created(child.id());
                    if let Ok(_l) = lock(root) {
                        let _ = ledger::write_keep(root, me);
                    }
                    watch = Watch::default();
                    continue;
                }
                let ram_blockers = if policy.guard_ram_secs.is_some() {
                    admit::blockers_with_ram_limits(
                        &[],
                        None,
                        None,
                        view.commit,
                        o.max_commit_pct,
                        o.min_avail_commit_mib,
                        view.ram_avail_mib,
                        o.min_free_ram_mib,
                    )
                } else {
                    Vec::new()
                };
                let (job_ram_mib, job_commit_mib) = if policy.enforce_ram_mib.is_some() {
                    match job_tree_ram_mib(child.id()) {
                        Some((ws, commit)) => (Some(ws), Some(commit)),
                        None => (None, None),
                    }
                } else {
                    (None, None)
                };
                match watch.judge_with_ram(
                    policy,
                    unix_now(),
                    capped,
                    used,
                    me.vram_mib,
                    util,
                    !ram_blockers.is_empty(),
                    job_ram_mib,
                ) {
                    Verdict::Fine => {}
                    Verdict::StopPower { capped_for } => {
                        eprintln!(
                            "vramorama: lease {} stops its job: the card has been power-capped for {capped_for:.0}s",
                            me.id
                        );
                        stopped = Some(Ended::PowerGuard);
                        kill_tree(child.id());
                    }
                    Verdict::StopVram { used_mib, limit_mib } => {
                        eprintln!(
                            "vramorama: lease {} stops its job: it holds {} MiB, over its limit of {} MiB",
                            me.id,
                            thousands(used_mib),
                            thousands(limit_mib)
                        );
                        stopped = Some(Ended::VramGuard);
                        kill_tree(child.id());
                    }
                    Verdict::StopJobRam { used_mib, limit_mib } => {
                        let commit_note =
                            job_commit_mib.map(|c| format!("; commit {} MiB", thousands(c))).unwrap_or_default();
                        eprintln!(
                            "vramorama: lease {} stops its job: its process tree uses {} MiB private RAM{commit_note}, over its --enforce-ram limit of {} MiB",
                            me.id,
                            thousands(used_mib),
                            thousands(limit_mib)
                        );
                        stopped = Some(Ended::JobRamLimit);
                        kill_tree(child.id());
                    }
                    Verdict::StopRam { pressed_for } => {
                        let why = if ram_blockers.is_empty() {
                            "system RAM/commit pressure".to_string()
                        } else {
                            ram_blockers.join("; also ")
                        };
                        eprintln!(
                            "vramorama: lease {} stops its job: {why} persisted for {pressed_for:.0}s",
                            me.id
                        );
                        stopped = Some(Ended::RamGuard);
                        kill_tree(child.id());
                    }
                    Verdict::StopIdle { idle_for } => {
                        eprintln!(
                            "vramorama: lease {} stops its job: it has stayed at or under {IDLE_UTIL_PCT:.0}% GPU use for {}, holding {} MiB untouched",
                            me.id,
                            duration(idle_for),
                            thousands(used)
                        );
                        stopped = Some(Ended::IdleGuard);
                        kill_tree(child.id());
                    }
                }
            }
            plog.pause(POLL);
        };
        if let Some(t) = tree.take() {
            t.release(o.quiet);
        }
        let ended = stopped.unwrap_or_else(|| crate::guard::classify_exit(policy, code));
        if ended == Ended::Paused && !o.quiet {
            eprintln!("vramorama: lease {}: the job paused itself (exit {code}, --pause-exit)", me.id);
        }
        backoff.note_end(ended, unix_now() - started_at);
        // A GPU reset logged since the job started (a little before, for clock skew).
        let reset =
            crate::tdr::recent_resets((unix_now() - started_at) as u64 + 120).iter().any(|t| *t >= started_at - 5.0);
        if !should_restart(ended, reset, restarts_left) {
            if reset && matches!(ended, Ended::Exit(c) if c != 0) {
                eprintln!("vramorama: lease {}: the job exited with {code} after a GPU reset was logged", me.id);
            }
            return Ok(if stopped.is_some() { 3 } else { code });
        }
        // After a power-guard stop the card must stay clear for a stretch that grows with each fruitless stop
        // in a row; a GPU reset needs only the cool-down.
        let need = backoff.clear_needed(policy, ended);
        restarts_left -= 1;
        eprintln!(
            "vramorama: lease {}: job ended ({ended:?}{}); starting it again in {RESTART_COOLDOWN_SECS}s{}, {restarts_left} restart(s) left",
            me.id,
            if reset { ", GPU reset logged" } else { "" },
            if need > 0.0 { format!(" and once nothing has blocked for {}", duration(need)) } else { String::new() }
        );
        // Keep the lease alive on this process while the job is down.
        me.job_pid = None;
        me.job_started = None;
        {
            let _l = lock(root)?;
            ledger::write_keep(root, me)?;
        }
        std::thread::sleep(Duration::from_secs(RESTART_COOLDOWN_SECS));
        plog.after_pause();
        let waited = Instant::now();
        let mut gate = ClearGate::default();
        let mut notes = admit::NoteLog::default();
        let mut released = false;
        let mut hinted = false;
        loop {
            let view = observe(sampler, scanner, card);
            let now = unix_now();
            plog.check(view.power.as_ref(), now);
            // The same health conditions that stop a new lease from being admitted: a power cap, memory
            // spilled into RAM, a commit charge near its limit, and low free physical RAM. A restart
            // that lands in any of them spends a restart and loads the whole job onto a scarce card
            // and scarce RAM for nothing.
            let blockers = admit::blockers_with_ram_limits(
                &view.spills,
                None,
                view.power.as_ref(),
                view.commit,
                o.max_commit_pct,
                o.min_avail_commit_mib,
                view.ram_avail_mib,
                o.min_free_ram_mib,
            );
            let note = if gate.open(now, !blockers.is_empty(), need) {
                if !released {
                    break;
                }
                // The reservation was given up while waiting: take a place in the queue like anyone else.
                match readmit(root, me, o, card, &view)? {
                    None => break,
                    Some(why) => Some(format!("the card is clear, but {why}")),
                }
            } else if blockers.is_empty() {
                Some(format!("the card is clear; waiting for it to stay clear for {}", duration(need)))
            } else {
                admit::blocked_note(&blockers, None)
                    .map(|n| format!("{n}; the job restarts once nothing has blocked for {}", duration(need)))
            };
            if let Some(n) = note.filter(|n| !o.quiet && notes.due(n, now)) {
                eprintln!("vramorama: {} lease {} (job down): {n}", crate::sys::fmt_local_secs(now), me.id);
            }
            if !hinted && !blockers.is_empty() && !o.quiet {
                hinted = true;
                for h in admit::routing_hints(&gpu::adapters(), card.luid) {
                    eprintln!("vramorama: lease {} (job down): other devices: {h}", me.id);
                }
            }
            if waited.elapsed() > RESTART_MAX_WAIT {
                eprintln!(
                    "vramorama: lease {}: the card did not stay clear for {} in {} (clear for {} at the end); giving up",
                    me.id,
                    duration(need),
                    duration(waited.elapsed().as_secs_f64()),
                    duration(gate.clear_for(now))
                );
                return Ok(3);
            }
            if !released && waited.elapsed() >= HOLD_RESERVATION {
                // Do not hold the card idle through a long wait: give the reservation up and queue again.
                released = true;
                me.state = State::Waiting;
                me.admitted_at = None;
                {
                    let _l = lock(root)?;
                    ledger::write_keep(root, me)?;
                }
                if !o.quiet {
                    eprintln!(
                        "vramorama: lease {}: gives up its {} MiB reservation while the job is down, so others can use the card; it queues again once the card has stayed clear for {}",
                        me.id,
                        thousands(me.vram_mib),
                        duration(need)
                    );
                }
            }
            // Checked again in 30 s, or at once when Windows reports a power change.
            plog.pause(Duration::from_secs(30));
        }
        child = job_command(o, tags).spawn().map_err(|e| format!("could not restart {}: {e}", o.argv[0]))?;
        tree = tree_for(&child, o);
        me.job_pid = Some(child.id());
        me.job_started = procs::created(child.id());
        let _l = lock(root)?;
        ledger::write_keep(root, me)?;
    }
}

enum Started {
    Attached(Child),
    Detached { pid: u32, how: &'static str },
}

/// Start the job so it outlives this session: no console, its own process group, and outside the
/// caller's job object. Agent hosts often run shells in a job object that forbids breakaway; then
/// the job is started through WMI instead (its parent becomes the WMI host, outside any session),
/// passing the whole environment so the lease and session tags survive.
fn detach(cmd: &mut Command, argv: &[String], out: Option<&str>, tags: &[(&str, String)]) -> Result<Started, String> {
    let (stdout, stderr) = match out {
        Some(p) => {
            let f = OpenOptions::new().create(true).append(true).open(p).map_err(|e| format!("{p}: {e}"))?;
            (Stdio::from(f.try_clone().map_err(|e| e.to_string())?), Stdio::from(f))
        }
        None => (Stdio::null(), Stdio::null()),
    };
    cmd.stdin(Stdio::null()).stdout(stdout).stderr(stderr);
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
    match cmd.spawn() {
        Ok(c) => Ok(Started::Detached { pid: c.id(), how: "detached" }),
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
            // Close our handles on the log first: cmd.exe opens `>>` targets without write
            // sharing and would fail on the spot while we still hold them.
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
            let pid = wmi_launch(argv, out, tags)?;
            Ok(Started::Detached { pid, how: "started through WMI, outside this session" })
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Runs in Windows PowerShell 5.1 (part of Windows). It inherits vramorama's environment plus the
/// job's tags and hands all of it to the new process: `EnvironmentVariables` replaces the
/// environment rather than adding to it.
const WMI_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
$skip = @('VRAMORAMA_WMI_CMDLINE', 'VRAMORAMA_WMI_CWD')
$envList = [string[]](Get-ChildItem env: | Where-Object { $skip -notcontains $_.Name } | ForEach-Object { "$($_.Name)=$($_.Value)" })
$startup = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ EnvironmentVariables = $envList; ShowWindow = [uint16]0 }
$r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ CommandLine = $env:VRAMORAMA_WMI_CMDLINE; CurrentDirectory = $env:VRAMORAMA_WMI_CWD; ProcessStartupInformation = $startup }
"$($r.ReturnValue) $($r.ProcessId)"
"#;

fn wmi_launch(argv: &[String], out: Option<&str>, tags: &[(&str, String)]) -> Result<u32, String> {
    let line = join_args(argv);
    let line = match out {
        Some(p) => format!("cmd.exe /d /s /c \"{line} >> \"{p}\" 2>&1\""),
        None => line,
    };
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?.display().to_string();
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let ps = format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe");
    let script: Vec<u8> = WMI_SCRIPT.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let output = Command::new(&ps)
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &base64(&script)])
        .env("VRAMORAMA_WMI_CMDLINE", &line)
        .env("VRAMORAMA_WMI_CWD", &cwd)
        .envs(tags.iter().map(|(k, v)| (*k, v.as_str())))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{ps}: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut words = text.split_whitespace();
    match (words.next(), words.next().and_then(|p| p.parse::<u32>().ok())) {
        (Some("0"), Some(pid)) => Ok(pid),
        _ => Err(format!("WMI launch failed: {} {}", text.trim(), String::from_utf8_lossy(&output.stderr).trim())),
    }
}

/// `vramorama preempt`: inspect actual VRAM use vs. projected leases and, when two or more leases are
/// admitted with an overrun leaving the card tight, push the 2nd (most recently admitted) lease back into
/// the queue with its `vram_mib` raised to its observed footprint so it cannot under-lease again.
pub fn preempt(
    dry_run: bool,
    slack_mib: u64,
    headroom_mib: u64,
    min_free_mib: u64,
    force: bool,
    adapter: Option<&str>,
) -> Result<(), String> {
    let root =
        ledger::dir().ok_or("cannot find your profile folder (USERPROFILE) for the ledger; set VRAMORAMA_HOME")?;
    let card = pick_card(adapter)?;
    let mut sampler = Sampler::open()?;
    let view = observe(&mut sampler, &mut Scanner::default(), &card);
    let leases = {
        let _l = lock(&root)?;
        prune(&root, &view.by_lease)
    };
    let ovs = ledger::overruns(&leases, &view.by_lease, slack_mib);
    for ov in &ovs {
        println!(
            "overrun: lease {} uses {} MiB vs {} MiB leased (+{} MiB)",
            ov.id,
            thousands(ov.used_mib),
            thousands(ov.leased_mib),
            thousands(ov.over_mib)
        );
    }
    let Some(victim_info) = ledger::overrun_victim(
        &leases,
        &view.by_lease,
        card.total_mib,
        view.used_mib,
        headroom_mib,
        slack_mib,
        min_free_mib,
    ) else {
        println!(
            "no overrun victim to preempt on {} ({} / {} MiB in use, headroom {} MiB, min-free {} MiB, slack {} MiB)",
            card.name,
            thousands(view.used_mib),
            thousands(card.total_mib),
            thousands(headroom_mib),
            thousands(min_free_mib),
            thousands(slack_mib)
        );
        return Ok(());
    };
    let victim = leases
        .iter()
        .find(|l| l.id == victim_info.id)
        .ok_or_else(|| format!("victim lease {} disappeared", victim_info.id))?
        .clone();
    let new_vram_mib = victim_info.used_mib.max(victim.vram_mib);
    println!(
        "victim: lease {} ({}) — using {} MiB vs {} MiB leased (+{} MiB); target re-queue VRAM = {} MiB",
        victim.id,
        victim.owner.as_deref().unwrap_or("–"),
        thousands(victim_info.used_mib),
        thousands(victim_info.leased_mib),
        thousands(victim_info.over_mib),
        thousands(new_vram_mib)
    );
    if dry_run {
        println!("(dry-run: no process stopped, no lease modified)");
        return Ok(());
    }
    // Always record requeue_requested so an updated supervisor can yield cleanly on its next poll.
    {
        let _l = lock(&root)?;
        let mut marked = victim.clone();
        marked.requeue_requested = true;
        ledger::write(&root, &marked)?;
    }
    if !force {
        println!(
            "set requeue_requested on lease {} (its supervisor will yield and re-queue; pass --force to stop and re-queue an older runner immediately)",
            victim.id
        );
        return Ok(());
    }
    // --force: stop the job tree and old runner, then re-queue a fresh waiting `vramorama run` with the
    // observed VRAM so the job goes back in the queue instead of staying dead.
    let job_pid = victim.job_pid;
    let runner_pid = victim.runner_pid;
    if let Some(pid) = job_pid {
        kill_tree(pid);
    }
    if runner_pid != std::process::id() {
        kill_tree(runner_pid);
    }
    {
        let _l = lock(&root)?;
        ledger::remove(&root, &victim.id);
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut cmd = Command::new(&exe);
    cmd.arg("run").arg("--vram").arg(format!("{new_vram_mib}M"));
    if let Some(owner) = &victim.owner {
        cmd.arg("--owner").arg(owner);
    }
    cmd.arg("--headroom").arg(headroom_mib.to_string());
    cmd.arg("--");
    cmd.arg("cmd.exe").arg("/d").arg("/s").arg("/c").arg(&victim.cmd);
    if let Some(cwd) = &victim.cwd {
        if Path::new(cwd).is_dir() {
            cmd.current_dir(cwd);
        }
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
    match cmd.spawn() {
        Ok(child) => {
            println!(
                "preempted lease {} (stopped job {:?} / runner {}) and re-queued as runner pid {} requesting {} MiB",
                victim.id,
                job_pid,
                runner_pid,
                child.id(),
                thousands(new_vram_mib)
            );
        }
        Err(e) => {
            println!(
                "preempted lease {} (stopped job {:?} / runner {}); could not auto-respawn into queue ({e}); command was:\n  {} run --vram {}M {}-- {}",
                victim.id,
                job_pid,
                runner_pid,
                exe.display(),
                new_vram_mib,
                victim.owner.as_deref().map_or(String::new(), |o| format!("--owner {o} ")),
                victim.cmd
            );
        }
    }
    Ok(())
}

/// `vramorama power`: board power against the power limits, for each NVIDIA card.
pub fn power(json_out: bool, adapter: Option<&str>) -> Result<(), String> {
    let mut all = crate::nvml::read();
    if let Some(w) = adapter {
        let w = w.to_ascii_lowercase();
        all.retain(|p| p.name.to_ascii_lowercase().contains(&w));
    }
    if all.is_empty() {
        return Err("no NVIDIA card with a readable power state (nvml.dll missing or no NVIDIA driver)".into());
    }
    if json_out {
        println!("{}", crate::json::Value::Arr(all.iter().map(crate::power::to_json).collect()));
        return Ok(());
    }
    let resets = crate::tdr::recent_resets(86_400);
    for p in &all {
        println!(
            "{}: drawing {:.0} W at {}% use; enforced limit {:.0} W, default limit {:.0} W: {}",
            p.name,
            p.draw_w,
            p.util_pct,
            p.enforced_w,
            p.default_w,
            if p.capped() { "CAPPED" } else { "ok" }
        );
        println!(
            "  read from NVML at {}; clock events: {}",
            crate::sys::fmt_local_secs(p.read_at),
            crate::power::clock_events(p)
        );
        if let Some(w) = crate::power::warning(p) {
            println!("  WARNING {w}");
        }
    }
    if resets.is_empty() {
        println!("GPU resets logged by Windows in the last 24 h: none");
    } else {
        let ago = (unix_now() - resets[0]).max(0.0);
        println!(
            "GPU resets logged by Windows in the last 24 h: {} (latest {} ago); a reset kills the jobs on the card",
            resets.len(),
            duration(ago)
        );
    }
    Ok(())
}

/// `vramorama leases`: the ledger and what a new request could get right now.
pub fn leases(json_out: bool, adapter: Option<&str>, headroom_mib: u64) -> Result<(), String> {
    let root =
        ledger::dir().ok_or("cannot find your profile folder (USERPROFILE) for the ledger; set VRAMORAMA_HOME")?;
    let card = pick_card(adapter)?;
    let mut sampler = Sampler::open()?;
    let view = observe(&mut sampler, &mut Scanner::default(), &card);
    let leases = {
        let _l = lock(&root)?;
        prune(&root, &view.by_lease)
    };
    let now = unix_now();
    let outstanding = ledger::outstanding(&leases, &view.by_lease, now);
    let avail = ledger::available(card.total_mib, view.used_mib, outstanding, headroom_mib);
    let legacy: Vec<String> = legacy_leases(&view.by_lease).into_iter().map(|l| l.id).collect();
    if json_out {
        use crate::json::{Value, obj};
        let list = leases
            .iter()
            .map(|l| {
                let mut v = l.to_json();
                if let Value::Obj(kv) = &mut v {
                    let using = view.by_lease.get(&l.id).copied().unwrap_or(0);
                    let overrun = if l.state == State::Admitted {
                        using.saturating_sub(l.vram_mib)
                    } else {
                        0
                    };
                    kv.push(("using_mib".into(), using.into()));
                    kv.push(("overrun_mib".into(), overrun.into()));
                    kv.push(("reservation_lapsed".into(), ledger::reservation_lapsed(l, now).into()));
                    let (state, left) = match ledger::reservation(l, now) {
                        ledger::Reservation::Held => ("held", None),
                        ledger::Reservation::Pending { left } => ("pending", Some(left)),
                        ledger::Reservation::Lapsed => ("lapsed", None),
                    };
                    kv.push(("reservation".into(), state.into()));
                    kv.push(("pending_left_secs".into(), left.into()));
                    kv.push(("legacy_ledger".into(), legacy.contains(&l.id).into()));
                }
                v
            })
            .collect();
        let out = obj([
            ("adapter", card.name.as_str().into()),
            ("total_mib", card.total_mib.into()),
            ("used_mib", view.used_mib.into()),
            ("reserved_mib", outstanding.into()),
            ("headroom_mib", headroom_mib.into()),
            ("available_mib", (avail.max(0) as u64).into()),
            ("unleased_mib", view.unleased_mib.into()),
            ("spilled", crate::scan::spills_json(&view.spills)),
            ("power", view.power.as_ref().map_or(Value::Null, crate::power::to_json)),
            ("leases", Value::Arr(list)),
        ]);
        println!("{out}");
        return Ok(());
    }
    println!(
        "{}: {} MiB; {} in use, {} reserved by running jobs, {} headroom: {} available for a new lease",
        card.name,
        thousands(card.total_mib),
        thousands(view.used_mib),
        thousands(outstanding),
        thousands(headroom_mib),
        thousands(avail.max(0) as u64)
    );
    if view.unleased_procs > 0 {
        println!(
            "  {} MiB of that is held by {} process(es) not started through `vramorama run`: they are respected, but cannot be queued",
            thousands(view.unleased_mib),
            view.unleased_procs
        );
    }
    if let Some(w) = crate::spill::warning(&view.spills) {
        println!("  WARNING {w}");
    }
    if let Some(w) = view.power.as_ref().and_then(crate::power::warning) {
        println!("  WARNING {w}");
    }
    let mut untracked: Vec<(&String, &u64)> =
        view.by_lease.iter().filter(|(id, _)| !leases.iter().any(|l| &l.id == *id)).collect();
    untracked.sort();
    if !untracked.is_empty() {
        let list: Vec<String> = untracked.iter().map(|(id, mib)| format!("{id} ({} MiB)", thousands(**mib))).collect();
        println!(
            "  NOTE running processes carry lease tags this ledger ({}) does not have: {}. They were queued by an older\n  \
             vramorama or in another ledger, so new leases do not queue behind them; their memory still counts as in use.",
            root.display(),
            list.join(", ")
        );
    }
    if !legacy.is_empty() {
        println!(
            "  NOTE leases marked * are in the ledger of vramorama 0.5 and earlier ({}); they are honored until they finish",
            ledger::legacy_dir().map(|d| d.display().to_string()).unwrap_or_default()
        );
    }
    if leases.is_empty() {
        println!("  (no leases)");
        return Ok(());
    }
    let width = crate::width();
    println!(
        "{:<9} {:<9} {:>9} {:>9} {:>8} {:>6}  {:<20} {:<15} COMMAND",
        "LEASE", "STATE", "VRAM MiB", "USING", "PID", "AGE", "OWNER", "SESSION"
    );
    for l in &leases {
        let state = match l.state {
            State::Waiting if l.deferred => "deferred",
            State::Waiting => "waiting",
            // Past the grace period an admitted lease stays reserved in full while pending, then is
            // charged only for what it holds.
            State::Admitted if ledger::reservation_lapsed(l, now) => "holding",
            State::Admitted if matches!(ledger::reservation(l, now), ledger::Reservation::Pending { .. }) => "pending",
            State::Admitted => "admitted",
        };
        let using = view.by_lease.get(&l.id).copied().unwrap_or(0);
        let age = (now - l.created).max(0.0) as u64;
        let line = format!(
            "{:<9} {:<9} {:>9} {:>9} {:>8} {:>6}  {:<20} {:<15} {}",
            if legacy.contains(&l.id) { format!("{}*", l.id) } else { l.id.clone() },
            state,
            thousands(l.vram_mib),
            thousands(using),
            l.job_pid.map_or("–".into(), |p| p.to_string()),
            if age < 3600 { format!("{}m", age / 60) } else { format!("{}h{:02}m", age / 3600, age / 60 % 60) },
            ellipsize(l.owner.as_deref().unwrap_or("–"), 20),
            lease_session(l).as_deref().unwrap_or("–"),
            l.cmd
        );
        println!("{}", ellipsize(&line, width));
    }
    for ov in ledger::overruns(&leases, &view.by_lease, ledger::OVERRUN_SLACK_MIB) {
        println!(
            "  WARNING lease {} uses {} MiB vs {} MiB leased (+{} MiB over lease)",
            ov.id,
            thousands(ov.used_mib),
            thousands(ov.leased_mib),
            thousands(ov.over_mib)
        );
    }
    if let Some(victim) = ledger::overrun_victim(
        &leases,
        &view.by_lease,
        card.total_mib,
        view.used_mib,
        headroom_mib,
        ledger::OVERRUN_SLACK_MIB,
        ledger::OVERRUN_MIN_FREE_MIB,
    ) {
        println!(
            "  WARNING overrun pressure on {}: `vramorama preempt --force` would push lease {} (using {} MiB vs {} MiB leased) back into the queue",
            card.name,
            victim.id,
            thousands(victim.used_mib),
            thousands(victim.leased_mib)
        );
    }
    for l in &leases {
        if let ledger::Reservation::Pending { left } = ledger::reservation(l, now) {
            println!(
                "  lease {} is pending: its unallocated memory is still reserved for {} more; `vramorama tag {} PID` (a process holding its memory that carries no tag, such as WSL's vmwp.exe) or `vramorama renew {}` keeps it, otherwise it falls off",
                l.id,
                duration(left),
                l.id,
                l.id
            );
        }
        if !l.tagged.is_empty() {
            let pids: Vec<String> = l.tagged.iter().map(|(p, _)| p.to_string()).collect();
            println!("  lease {} has attributed process(es): {}", l.id, pids.join(", "));
        }
    }
    for l in leases.iter().filter(|l| !l.after.is_empty() && l.state == State::Waiting) {
        println!(
            "  lease {} {} --after {}",
            l.id,
            if l.deferred { "waits for this work to unload:" } else { "has seen this work unload:" },
            l.after.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ppid: u32) -> procs::Entry {
        procs::Entry { ppid, exe: "test.exe".into() }
    }

    fn mem(created: u64, ws_mib: u64, commit_mib: u64) -> procs::Mem {
        procs::Mem { created, private_ws: ws_mib * MIB, ws: ws_mib * MIB, peak_ws: ws_mib * MIB, commit: commit_mib * MIB }
    }

    #[test]
    fn tree_ram_sums_descendants_skips_reused_pids_and_handles_missing_root() {
        let mut table = HashMap::new();
        table.insert(10, entry(1));
        table.insert(20, entry(10));
        table.insert(30, entry(20)); // grandchild
        table.insert(40, entry(10)); // reused pid: older than parent 10
        table.insert(50, entry(99)); // unrelated process

        let mut mem_map = HashMap::new();
        mem_map.insert(10, mem(1000, 500, 700));
        mem_map.insert(20, mem(1100, 1024, 1500));
        mem_map.insert(30, mem(1200, 2048, 2500));
        mem_map.insert(40, mem(500, 9999, 9999));
        mem_map.insert(50, mem(1500, 8888, 8888));

        assert_eq!(tree_ram_mib(10, &table, &mem_map), Some((3572, 4700)));
        assert_eq!(tree_ram_mib(999, &table, &mem_map), None);
        assert_eq!(tree_ram_mib(10, &table, &HashMap::new()), None);
    }
}
