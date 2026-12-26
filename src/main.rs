//! vramorama: who is holding my GPU?

// Off Windows only `report` exists, so most of the shared code is unused there.
#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
mod admit;
mod after;
mod crash;
mod doctor;
mod guard;
mod hook;
mod idle;
mod jobtree;
mod json;
mod ledger;
mod owner;
mod parse;
mod power;
mod report;
mod respawn;
mod sessions;
mod spill;
mod supervisor;
mod tdr;
mod thrash;
mod transcripts;

#[cfg(windows)]
mod agents;
#[cfg(windows)]
mod app;
#[cfg(windows)]
mod evt;
#[cfg(windows)]
mod forensics;
#[cfg(windows)]
mod gpu;
#[cfg(windows)]
mod gui;
#[cfg(windows)]
mod nvml;
#[cfg(windows)]
mod powerwatch;
#[cfg(windows)]
mod procs;
#[cfg(windows)]
mod run;
#[cfg(windows)]
mod scan;
#[cfg(windows)]
mod sys;
#[cfg(windows)]
mod sysinfo;

const HELP: &str = "\
vramorama: who is holding my GPU?

USAGE
  vramorama [ps] [--json] [--all] [--min MIB] [--wide] [--trace]
      Processes holding GPU memory now, with the agent session that launched each one.
  vramorama sessions [--json] [--all] [--min MIB] [--min-ram MIB] [--wide]
      GPU memory and RAM per agent session (Claude Code, Claude Cowork, the ChatGPT app's
      Codex, the Codex CLI) and per app. Labelled jobs count against the session that started
      them; the agent's own process is counted apart. Lists sessions holding GPU memory or at
      least --min-ram MiB of RAM (default 256).
  vramorama ram [--json] [--min MIB] [--wide]
      Processes of agent sessions by RAM (private working set, as Task Manager shows), with the
      agents' own processes and untagged processes of 1 GiB or more. --min defaults to 64 here.
  vramorama thrash [--window SECS] [--json]
      Watch the card for SECS (default 30), sampling every second, and say whether processes
      are taking turns on it: jobs that together need more than the card has, which Windows
      runs by swapping their memory in and out over PCIe. Nothing errors; everything crawls.
  vramorama watch [--interval SECS] [--log FILE] [--quiet] [--all] [--min MIB]
      Refresh every SECS (default 5), keeping each process's and each owner's peak
      (the running watermark). --log appends one JSON line per sample.
  vramorama report FILE [--json] [--by owner|session]
      Summarise a watch log: GiB-hours, peak and time held per owner (job label, or session),
      or with --by session per agent session.
  vramorama trace PID
      Find the agent transcript whose session launched PID (for untagged processes).
  vramorama run --vram SIZE [--owner NAME] [--detach [--out FILE]] [--wait SECS]
                [--settle SECS] [--headroom MIB] [--adapter NAME] [--strict-fifo] [--quiet]
                [--restart N] [--guard-power SECS] [--guard-ram SECS] [--pause-exit CODE]
                [--enforce-vram SLACK_MIB] [--enforce-ram SIZE] [--guard-idle SECS]
                [--max-commit PCT] [--min-avail-commit-gib GIB] [--min-free-ram-gib GIB]
                [--allow-display-off] [--no-keep-awake] [--keep-tree]
                [--after TARGET]... [--after-quiet SECS] [--pending-secs SECS] -- COMMAND...
      Wait until SIZE (e.g. 9G, 6000M) fits on the card, first come first served, then
      run COMMAND tagged VRAMORAMA_LEASE=<id> and keep the reservation until it and its
      children exit. A small request may go ahead of a larger one that cannot start yet, if
      the larger one would still fit afterwards (--strict-fifo turns that off). Nothing is
      admitted while the card is power-capped (see `power`), the system commit charge is at
      or above --max-commit PCT of its limit (default 92; 0 turns that off), available commit is
      below --min-avail-commit-gib GIB, or free physical RAM is below --min-free-ram-gib GIB
      (default from env VRAMORAMA_MIN_FREE_RAM_GIB when set, else 0).
      Every check reads
      the card afresh, every 2 s and at once when Windows reports a power change (AC or battery,
      plan, power mode, display, lid, sleep and resume); a waiting line names every condition
      that blocks, with the time it was read, and is repeated each minute. While the job runs
      `run` asks Windows to keep the machine awake and the screen on, so it does not drop into
      Modern Standby mid-job (a frequent trigger of the crashes `crashes` finds); that changes
      no setting and ends with the job. --allow-display-off lets the screen switch off,
      --no-keep-awake asks for nothing. --detach starts it outside this session (output to --out)
      and then cannot hold the machine awake.
      The job runs in a Job Object: if vramorama dies the job dies with it, and when the job's main
      process exits, processes it left behind are listed and terminated so their RAM comes back.
      --keep-tree skips this for a job that leaves a daemon running on purpose. (--detach: no job object.)
      A lease reserves its whole SIZE for 10 min after admission (the job loading its model), then
      stays pending for --pending-secs SECS (default 600; 0 skips it): still reserved in full, so
      nothing is admitted onto that memory, and shown as `pending` by `leases` and in the waiting
      lines of the requests it holds back. `tag` or `renew` before it ends keeps the lease; with
      no tag, renewal or attributed use it falls off (logged once) and the lease is charged only
      for what its own processes hold. A 0.15 binary reading the same ledger ignores the pending
      stage and the tags: it drops the reservation after the 10 min.
      --after TARGET (repeatable) queues behind work that was not started through `run`: the
      lease is not considered until TARGET holds under 256 MiB on the card and has stayed so for
      --after-quiet SECS (default 120), so a job that unloads one model and loads the next is
      not cut into. TARGET is a pid, pid:N, session:ID (an agent session, e.g. claude:2b87abc0),
      owner:LABEL, cwd:FOLDER (the [name] `ps` shows) or lease:ID (until that lease ends).
      While it waits the lease is `deferred`: later requests may backfill only if they leave
      room for it on an otherwise empty card.
      Supervised runs (opt-in, the job stays attached to this process; they only ever stop a job
      that `run` itself started):
        --restart N          start the job again, up to N times, after a Windows GPU reset (a TDR
                             event logged while it ran), a --guard-power stop or a --guard-ram stop;
                             the job should resume from its own checkpoint. Other failures are not
                             retried. After a guard stop it waits until nothing (power cap, spill,
                             commit charge, free RAM) has blocked for 1.5 guard windows, doubled for
                             each fruitless stop in a row (30 min at most); it gives its reservation
                             up after 5 min of waiting and queues again.
        --guard-power SECS   stop the job if the card stays power-capped for SECS seconds.
        --guard-ram SECS     stop the job if host RAM/commit limits (--min-free-ram-gib,
                             --max-commit, --min-avail-commit-gib) stay breached for SECS seconds;
                             restarted like --guard-power once memory clears.
        --pause-exit CODE    the job exits with CODE when it sees the card blocked and has
                             saved its checkpoint (between steps, not mid-kernel); it is
                             restarted like a --guard-power stop; only a pause within
                             3 min of the start lengthens the next wait.
        --enforce-vram MIB   stop the job if it holds more than its lease plus MIB.
        --enforce-ram SIZE   stop the job if its process tree's private RAM exceeds SIZE (e.g. 12G);
                             not restarted.
        --guard-idle SECS    stop the job if its GPU compute use has stayed at or under 1% for SECS
                             seconds straight: it loaded a model (a server, a one-shot script) and
                             nothing has used it since, so the lease is freed instead of sitting on
                             the card unattended. A stop here is not restarted. Not read from
                             total utilization: a burst of real use at any point resets the clock,
                             so a server that is actually answering requests is never touched.
  vramorama power [--json] [--adapter NAME]
      Board power, the enforced power limit and the driver's default limit. A laptop GPU held
      to under half its default (a 15 W cap against 80 W) runs many times slower, and one long
      kernel can pass Windows' 2 s limit and reset the card for every session. Also lists the GPU
      resets Windows logged in the last 24 hours.
  vramorama crashes [--days N] [--last N] [--log FILE] [--json]
      Why the machine rebooted, from the Windows event log (read-only): every unexpected reboot in the
      last N days (default 30) with its bugcheck decoded (0x10E VIDEO_MEMORY_MANAGEMENT_INTERNAL, 0x116
      VIDEO_TDR_FAILURE, ...), the module a fault names, whether Modern Standby was in progress, GPU
      resets before it, and a verdict: memory pressure, a standby fault, a TDR cascade, or a driver fault
      with one job running (not contention). Lined up with a `watch --log` file (--log FILE, else the
      .jsonl files in ~/.vramorama) for what held the GPU and RAM just before. --last N shows N incidents.
  vramorama doctor [--days N] [--log FILE] [--json]
      Risk checks, read-only, each with advice: screen-off and sleep timeouts on a Modern Standby PC,
      the display driver's age, commit charge and free RAM, spill into shared GPU memory, a power cap,
      recent GPU resets and the crash record. Changes no setting.
  vramorama leases [--json] [--headroom MIB] [--adapter NAME]
      Current leases, and how much a new request could get now.
  vramorama preempt [--dry-run] [--slack MIB] [--headroom MIB] [--min-free MIB] [--force] [--adapter NAME]
      Check actual VRAM use vs. projected leases. When 2+ leases are admitted, at least one overruns
      its lease by more than --slack (default 512 MiB), and free VRAM drops below --headroom + --min-free
      (default 512 + 1536 MiB), push the 2nd (newest) admitted lease back into the queue with its VRAM
      raised to its observed usage. With --force, stop an older runner's job and re-queue it immediately.
  vramorama tag LEASE PID... [--force]
      Attribute processes to an admitted lease: the memory they hold on the card counts as the lease's
      own (WSL's GPU memory shows as an untagged vmwp.exe), and its reservation starts over. Only the
      lease's own job, the session or owner that asked for it, or --force may.
  vramorama renew LEASE [--force]
      Restart an admitted lease's reservation (10 min reserved, then pending) without attributing anything.
  vramorama hook
      Claude Code PreToolUse hook: blocks WMI / Task Scheduler launches that would
      strip a job's session tags (exit code 2 with the reason on stderr).
  vramorama idle [--window SECS] [--min MIB] [--json]
      Processes that held memory but did no GPU work for SECS (default 20). Stale means
      the agent session that started it has ended; untagged processes are never stale.
  vramorama gui [--port N] [--no-open] [--interval SECS] [--all] [--min MIB]
      A live page in your browser: memory by agent session and by app, an hour of
      history, processes, idle and stale holders, leases, and trace. Served on 127.0.0.1
      (default port 7787; 0 picks a free one) with an access token; read-only.
  vramorama reclaim [PID...] [--ram] [--force] [--window SECS]
      Re-check idle holders (all stale ones if no PID is given) and print the command
      that would free their memory. With --ram, free RAM instead: jobs of ended sessions
      holding 1 GiB or more, or the PIDs you name. A job that something above restarts is
      stopped from the top, with its tree (taskkill /T). reclaim only prints the command; vramorama
      stops a process only when it is a job `run` started with --guard-power, --guard-ram, --enforce-vram, --enforce-ram or --guard-idle.

OPTIONS
  --json        machine-readable output
  --all         include integrated and software adapters
  --min MIB     hide processes holding less than MIB (default 16; 256 for idle)
  --wide        do not truncate to the console width
  --trace       run `trace` for every untagged process
  --headroom    MiB left free for the desktop and drivers when admitting (default 512)
  --settle      seconds the memory must stay free, and stop growing, before admission (default 15)

OWNERSHIP
  A process is tagged by environment variables it inherited:
    VRAMORAMA_OWNER          any label you choose (names the job)
    CLAUDE_CODE_SESSION_ID   set by Claude Code in every shell it starts; Claude Cowork
                             sessions also set CLAUDE_CODE_ENTRYPOINT=local-agent
    CODEX_THREAD_ID          set by Codex (the ChatGPT app's agent, the Codex CLI) on
                             every command it runs
    AI_AGENT                 set by some agent harnesses
  Jobs launched through WMI (Invoke-CimMethod Win32_Process) or Task Scheduler start
  with a clean environment and lose these tags; `trace` searches transcripts instead.

FILES
  The lease ledger is in ~/.vramorama (VRAMORAMA_HOME overrides it): outside AppData,
  which Windows redirects per app for the Claude and ChatGPT desktop apps.
";

#[derive(Default)]
pub struct Opts {
    pub json: bool,
    pub all: bool,
    pub min_mib: u64,
    pub wide: bool,
    pub trace: bool,
    pub interval: f64,
    pub log: Option<String>,
    pub quiet: bool,
    pub headroom_mib: u64,
    pub adapter: Option<String>,
    pub window: Option<f64>,
    pub force: bool,
    pub ram: bool,
    pub min_given: bool,
    pub port: Option<u16>,
    pub no_open: bool,
    pub by_session: bool,
    pub min_ram: Option<u64>,
    pub days: Option<f64>,
    pub last: Option<usize>,
    pub dry_run: bool,
    pub slack_mib: Option<u64>,
    pub min_free_mib: Option<u64>,
    pub positional: Vec<String>,
}

fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts { min_mib: 16, interval: 5.0, headroom_mib: 512, ..Default::default() };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--json" => o.json = true,
            "--all" => o.all = true,
            "--wide" => o.wide = true,
            "--trace" => o.trace = true,
            "--quiet" | "-q" => o.quiet = true,
            "--min" => {
                o.min_mib = value("--min")?.parse().map_err(|_| "--min takes a whole number of MiB")?;
                o.min_given = true;
            }
            "--min-ram" => {
                o.min_ram = Some(value("--min-ram")?.parse().map_err(|_| "--min-ram takes a whole number of MiB")?)
            }
            "--days" => {
                let d: f64 = value("--days")?.parse().map_err(|_| "--days takes a number of days")?;
                if !(0.04..=3650.0).contains(&d) {
                    return Err("--days must be between 0.04 and 3650".into());
                }
                o.days = Some(d);
            }
            "--last" => o.last = Some(value("--last")?.parse().map_err(|_| "--last takes a count")?),
            "--force" => o.force = true,
            "--dry-run" => o.dry_run = true,
            "--slack" => o.slack_mib = Some(value("--slack")?.parse().map_err(|_| "--slack takes MiB")?),
            "--min-free" => o.min_free_mib = Some(value("--min-free")?.parse().map_err(|_| "--min-free takes MiB")?),
            "--ram" => o.ram = true,
            "--no-open" => o.no_open = true,
            "--port" => o.port = Some(value("--port")?.parse().map_err(|_| "--port takes a number from 0 to 65535")?),
            "--window" => {
                let w: f64 = value("--window")?.parse().map_err(|_| "--window takes seconds")?;
                if !(2.0..=3600.0).contains(&w) {
                    return Err("--window must be between 2 and 3600 seconds".into());
                }
                o.window = Some(w);
            }
            "--interval" | "-n" => {
                o.interval = value("--interval")?.parse().map_err(|_| "--interval takes seconds")?;
                if !(0.5..=86_400.0).contains(&o.interval) {
                    return Err("--interval must be between 0.5 and 86400 seconds".into());
                }
            }
            "--log" => o.log = Some(value("--log")?),
            "--by" => {
                o.by_session = match value("--by")?.as_str() {
                    "session" => true,
                    "owner" | "job" => false,
                    other => return Err(format!("--by takes owner or session, not {other}")),
                }
            }
            "--adapter" => o.adapter = Some(value("--adapter")?),
            "--headroom" => o.headroom_mib = value("--headroom")?.parse().map_err(|_| "--headroom takes MiB")?,
            s if s.starts_with('-') => return Err(format!("unknown option {s}; see --help")),
            s => o.positional.push(s.to_string()),
        }
    }
    Ok(o)
}

fn dispatch(args: &[String]) -> Result<i32, String> {
    let (cmd, rest) = match args.first().map(String::as_str) {
        None => ("ps", args),
        Some(s) if s.starts_with('-') && !matches!(s, "-h" | "--help" | "-V" | "--version") => ("ps", args),
        Some(s) => (s, &args[1..]),
    };
    match cmd {
        "-h" | "--help" | "help" => {
            print!("{HELP}");
            Ok(0)
        }
        "-V" | "--version" | "version" => {
            println!("vramorama {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        "hook" => {
            // A hook that fails must not block the agent, so unreadable input is a pass.
            let mut input = String::new();
            if std::io::Read::read_to_string(&mut std::io::stdin(), &mut input).is_err() {
                return Ok(0);
            }
            if !hook::should_block(&input) {
                return Ok(0);
            }
            let exe = std::env::current_exe().map_or_else(|_| "vramorama".into(), |p| p.display().to_string());
            eprintln!("{}", hook::reason(&exe));
            Ok(2)
        }
        "report" => {
            let o = parse_opts(rest)?;
            let [path] = o.positional.as_slice() else { return Err("usage: vramorama report FILE".into()) };
            let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            let r = report::summarise(&text, o.by_session);
            if o.json {
                println!("{}", report::to_json(&r));
            } else {
                print!("{}", report::render(&r, if o.wide { usize::MAX } else { width() }));
            }
            Ok(0)
        }
        "run" => os_run(rest),
        "ps" | "sessions" | "ram" | "thrash" | "watch" | "trace" | "leases" | "preempt" | "idle" | "gui" | "power"
        | "crashes" | "doctor" => os_command(cmd, parse_opts(rest)?).map(|()| 0),
        "reclaim" => os_reclaim(parse_opts(rest)?),
        "tag" | "renew" => os_tag(cmd, parse_opts(rest)?).map(|()| 0),
        other => Err(format!("unknown command {other}; see --help")),
    }
}

#[cfg(windows)]
fn os_command(cmd: &str, o: Opts) -> Result<(), String> {
    match cmd {
        "ps" => app::ps(&o),
        "sessions" => app::sessions(&o),
        "ram" => app::ram(&o),
        "thrash" => {
            let window = o.window.unwrap_or(30.0);
            if window < 10.0 {
                return Err("thrash needs a --window of at least 10 seconds".into());
            }
            app::thrash(&o, window)
        }
        "watch" => app::watch(&o),
        "leases" => run::leases(o.json, o.adapter.as_deref(), o.headroom_mib),
        "preempt" => run::preempt(
            o.dry_run,
            o.slack_mib.unwrap_or(ledger::OVERRUN_SLACK_MIB),
            o.headroom_mib,
            o.min_free_mib.unwrap_or(ledger::OVERRUN_MIN_FREE_MIB),
            o.force,
            o.adapter.as_deref(),
        ),
        "power" => run::power(o.json, o.adapter.as_deref()),
        "crashes" => forensics::crashes(&o),
        "doctor" => forensics::doctor(&o),
        "gui" => gui::gui(gui::GuiOpts {
            port: o.port.unwrap_or(7787),
            open: !o.no_open,
            interval: if o.interval == 5.0 { 2.0 } else { o.interval },
            all: o.all,
            min_mib: o.min_mib,
        }),
        "idle" => {
            let o = Opts { min_mib: if o.min_given { o.min_mib } else { 256 }, ..o };
            let window = o.window.unwrap_or(20.0);
            app::idle(&o, window)
        }
        _ => {
            let [pid] = o.positional.as_slice() else { return Err("usage: vramorama trace PID".into()) };
            app::trace(pid.parse().map_err(|_| format!("not a pid: {pid}"))?)
        }
    }
}

fn env_min_free_ram_mib(raw: Option<&str>) -> Result<u64, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else { return Ok(0) };
    let gib: f64 = s
        .parse()
        .ok()
        .filter(|v: &f64| v.is_finite() && *v >= 0.0)
        .ok_or("VRAMORAMA_MIN_FREE_RAM_GIB takes non-negative GiB")?;
    Ok((gib * 1024.0).ceil() as u64)
}

/// `run` options come before `--`; everything after it is the command.
#[cfg(windows)]
fn os_run(args: &[String]) -> Result<i32, String> {
    let split = args.iter().position(|a| a == "--");
    let (flags, argv) = match split {
        Some(i) => (&args[..i], args[i + 1..].to_vec()),
        None => return Err("usage: vramorama run --vram SIZE [options] -- COMMAND...".into()),
    };
    if argv.is_empty() {
        return Err("no command after --".into());
    }
    let mut o = run::RunOpts {
        vram_mib: 0,
        owner: None,
        detach: false,
        out: None,
        wait_secs: None,
        settle_secs: 15.0,
        headroom_mib: 512,
        adapter: None,
        quiet: false,
        strict_fifo: false,
        max_commit_pct: doctor::DEFAULT_MAX_COMMIT_PCT,
        min_avail_commit_mib: 0,
        min_free_ram_mib: env_min_free_ram_mib(std::env::var("VRAMORAMA_MIN_FREE_RAM_GIB").ok().as_deref())?,
        awake: sys::Awake::SystemAndDisplay,
        keep_tree: false,
        policy: guard::Policy::default(),
        after: Vec::new(),
        after_quiet_secs: after::DEFAULT_QUIET_SECS,
        pending_secs: ledger::PENDING_SECS,
        argv,
    };
    let mut it = flags.iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or(format!("{name} needs a value"));
        let secs =
            |s: String, name: &str| s.parse::<f64>().ok().filter(|v| *v >= 0.0).ok_or(format!("{name} takes seconds"));
        match a.as_str() {
            "--vram" => o.vram_mib = ledger::parse_size_mib(&value("--vram")?)?,
            "--owner" => o.owner = Some(value("--owner")?),
            "--detach" => o.detach = true,
            "--out" => o.out = Some(value("--out")?),
            "--wait" => o.wait_secs = Some(secs(value("--wait")?, "--wait")?),
            "--settle" => o.settle_secs = secs(value("--settle")?, "--settle")?,
            "--headroom" => o.headroom_mib = value("--headroom")?.parse().map_err(|_| "--headroom takes MiB")?,
            "--adapter" => o.adapter = Some(value("--adapter")?),
            "--quiet" | "-q" => o.quiet = true,
            "--strict-fifo" => o.strict_fifo = true,
            "--max-commit" => {
                o.max_commit_pct = value("--max-commit")?
                    .trim_end_matches('%')
                    .parse()
                    .ok()
                    .filter(|p| *p <= 100)
                    .ok_or("--max-commit takes a percentage from 0 to 100")?
            }
            "--min-avail-commit-gib" => {
                let gib: f64 = value("--min-avail-commit-gib")?
                    .parse()
                    .ok()
                    .filter(|v: &f64| v.is_finite() && *v >= 0.0)
                    .ok_or("--min-avail-commit-gib takes non-negative GiB")?;
                o.min_avail_commit_mib = (gib * 1024.0).ceil() as u64;
            }
            "--min-free-ram-gib" => {
                let gib: f64 = value("--min-free-ram-gib")?
                    .parse()
                    .ok()
                    .filter(|v: &f64| v.is_finite() && *v >= 0.0)
                    .ok_or("--min-free-ram-gib takes non-negative GiB")?;
                o.min_free_ram_mib = (gib * 1024.0).ceil() as u64;
            }
            "--after" => o.after.push(after::Target::parse(&value("--after")?)?),
            "--after-quiet" => o.after_quiet_secs = secs(value("--after-quiet")?, "--after-quiet")?,
            "--pending-secs" => o.pending_secs = secs(value("--pending-secs")?, "--pending-secs")?,
            "--allow-display-off" => o.awake = sys::Awake::System,
            "--no-keep-awake" => o.awake = sys::Awake::Off,
            "--keep-tree" => o.keep_tree = true,
            "--restart" => o.policy.restarts = value("--restart")?.parse().map_err(|_| "--restart takes a count")?,
            "--guard-power" => o.policy.guard_power_secs = Some(secs(value("--guard-power")?, "--guard-power")?),
            "--guard-ram" => o.policy.guard_ram_secs = Some(secs(value("--guard-ram")?, "--guard-ram")?),
            "--pause-exit" => {
                let code: i32 = value("--pause-exit")?.parse().map_err(|_| "--pause-exit takes an exit code")?;
                if code == 0 || code == 3 {
                    return Err("--pause-exit cannot be 0 (success) or 3 (a guard stop)".into());
                }
                o.policy.pause_exit = Some(code);
            }
            "--enforce-vram" => {
                o.policy.enforce_vram_slack_mib =
                    Some(value("--enforce-vram")?.parse().map_err(|_| "--enforce-vram takes MiB of slack")?)
            }
            "--enforce-ram" => o.policy.enforce_ram_mib = Some(ledger::parse_size_mib(&value("--enforce-ram")?)?),
            "--guard-idle" => o.policy.guard_idle_secs = Some(secs(value("--guard-idle")?, "--guard-idle")?),
            s => return Err(format!("unknown run option {s}; see --help")),
        }
    }
    if o.vram_mib == 0 {
        return Err("run needs --vram SIZE (for example --vram 9G)".into());
    }
    if o.out.is_some() && !o.detach {
        return Err("--out only applies with --detach".into());
    }
    if o.detach && o.policy.supervised() {
        return Err(
            "--restart, --guard-power, --guard-ram, --enforce-vram, --enforce-ram and --guard-idle need `run` to stay attached; \
start `run` itself detached (for example with Start-Process or the agent's own background launch)"
                .into(),
        );
    }
    run::run(&o)
}

#[cfg(windows)]
fn os_tag(cmd: &str, o: Opts) -> Result<(), String> {
    let usage = if cmd == "tag" { "usage: vramorama tag LEASE PID..." } else { "usage: vramorama renew LEASE" };
    let [lease, pids @ ..] = o.positional.as_slice() else { return Err(usage.into()) };
    if (cmd == "tag") == pids.is_empty() {
        return Err(usage.into());
    }
    let pids =
        pids.iter().map(|p| p.parse::<u32>().map_err(|_| format!("not a pid: {p}"))).collect::<Result<Vec<_>, _>>()?;
    run::renew(lease, &pids, o.force)
}

#[cfg(not(windows))]
fn os_tag(_cmd: &str, _o: Opts) -> Result<(), String> {
    Err("`tag` and `renew` need Windows in this version.".into())
}

#[cfg(windows)]
fn os_reclaim(o: Opts) -> Result<i32, String> {
    let pids = o
        .positional
        .iter()
        .map(|p| p.parse::<u32>().map_err(|_| format!("not a pid: {p}")))
        .collect::<Result<Vec<_>, _>>()?;
    app::reclaim(&pids, o.force, o.window.unwrap_or(10.0), o.ram)
}

#[cfg(not(windows))]
fn os_reclaim(_o: Opts) -> Result<i32, String> {
    Err("`reclaim` needs Windows in this version.".into())
}

#[cfg(not(windows))]
fn os_run(_args: &[String]) -> Result<i32, String> {
    Err("`run` needs Windows in this version; a Linux (NVML) backend is planned.".into())
}

#[cfg(not(windows))]
fn os_command(cmd: &str, _o: Opts) -> Result<(), String> {
    Err(format!("`{cmd}` needs Windows in this version; a Linux (NVML) backend is planned. `report` works everywhere."))
}

#[cfg(windows)]
fn width() -> usize {
    sys::console().unwrap_or(160)
}

#[cfg(not(windows))]
fn width() -> usize {
    std::env::var("COLUMNS").ok().and_then(|c| c.parse().ok()).unwrap_or(160)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("vramorama: {e}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_min_free_ram_parses_gib_and_rejects_bad_values() {
        assert_eq!(env_min_free_ram_mib(None), Ok(0));
        assert_eq!(env_min_free_ram_mib(Some("  ")), Ok(0));
        assert_eq!(env_min_free_ram_mib(Some("6")), Ok(6 * 1024));
        assert_eq!(env_min_free_ram_mib(Some("6.5")), Ok(6656));
        assert!(env_min_free_ram_mib(Some("-1")).is_err());
        assert!(env_min_free_ram_mib(Some("abc")).is_err());
    }
}
