use crate::topology::{pmu_cpus, socket_of, Observed, Scope};
use perf_event::events::{Cache, CacheId, CacheOp, CacheResult, Dynamic, Hardware};
use perf_event::{Builder, Counter, ReadFormat};
use std::collections::BTreeMap;
use std::error::Error;
use std::time::Instant;

type BoxErr = Box<dyn Error>;

enum Outcome {
    Ready(Counter, f64),
    /// Uncore domain/event does not exist on this system. Skipped silently.
    Absent,
    /// Event is not supported by this CPU's PMU (e.g. hybrid core types).
    /// Reported once per metric with the affected CPU list.
    Unsupported,
}

type Opened = Result<Outcome, BoxErr>;

pub struct Sample {
    pub metric: &'static str,
    pub socket: Option<usize>,
    pub cpu: Option<usize>,
    pub value: String,
}

pub trait Bundle {
    fn enable(&mut self) -> Result<(), BoxErr>;
    fn disable(&mut self) -> Result<(), BoxErr>;
    fn reset(&mut self) -> Result<(), BoxErr>;
    fn read(&mut self) -> Result<Vec<Sample>, BoxErr>;
}

#[derive(Default)]
pub struct BundleConfig {
    pub rapl: bool,
    pub misses: bool,
    pub cstates: bool,
    pub cycles: bool,
}

impl BundleConfig {
    pub fn from_env() -> Self {
        let raw = std::env::var("LG_METRICS").unwrap_or_default();
        let mut cfg = Self::default();
        for tok in raw.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            match tok {
                "rapl" => cfg.rapl = true,
                "misses" => cfg.misses = true,
                "cstates" => cfg.cstates = true,
                "cycles" => cfg.cycles = true,
                other => eprintln!("libgreen: unknown metric '{other}' in LG_METRICS"),
            }
        }
        cfg
    }

    /// The time bundle is always first. Callers must enable bundles in reverse
    /// order so that time starts last and stops first.
    pub fn create_bundles(&self, obs: &Observed) -> Result<Vec<Box<dyn Bundle>>, BoxErr> {
        let mut bundles: Vec<Box<dyn Bundle>> = vec![Box::new(TimeBundle::default())];
        if self.rapl {
            bundles.push(Box::new(RaplBundle::new(&obs.package_cpus)?));
        }
        if self.cycles {
            bundles.push(Box::new(CyclesBundle::new(&obs.cpus)?));
        }
        if self.misses {
            bundles.push(Box::new(MissesBundle::new(&obs.cpus)?));
        }
        if self.cstates {
            bundles.push(Box::new(CStateBundle::new(&obs.cpus, &obs.package_cpus)?));
        }
        Ok(bundles)
    }
}

struct Probe {
    counter: Counter,
    metric: &'static str,
    cpu: usize,
    socket: Option<usize>,
    report_cpu: bool,
    timed: bool,
    scale: f64,
}

struct ProbeSet {
    bundle: &'static str,
    probes: Vec<Probe>,
    attempted: usize,
    unsupported: BTreeMap<&'static str, Vec<usize>>,
}

fn fmt_cpus(cpus: &[usize]) -> String {
    let mut v = cpus.to_vec();
    v.sort_unstable();
    v.dedup();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < v.len() {
        let start = v[i];
        let mut end = start;
        while i + 1 < v.len() && v[i + 1] == end + 1 {
            i += 1;
            end = v[i];
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
        i += 1;
    }
    parts.join(",")
}

impl ProbeSet {
    fn new(bundle: &'static str) -> Self {
        Self {
            bundle,
            probes: Vec::new(),
            attempted: 0,
            unsupported: BTreeMap::new(),
        }
    }

    /// `timed` must be true only for counters built with
    /// `TOTAL_TIME_ENABLED | TOTAL_TIME_RUNNING` in their read format.
    fn add(
        &mut self,
        metric: &'static str,
        cpu: usize,
        report_cpu: bool,
        timed: bool,
        open: impl FnOnce() -> Opened,
    ) {
        match open() {
            Ok(Outcome::Ready(counter, scale)) => {
                self.attempted += 1;
                let socket = socket_of(cpu);
                if socket.is_none() {
                    eprintln!(
                        "libgreen: {}: cannot determine socket of cpu {cpu}",
                        self.bundle
                    );
                }
                self.probes.push(Probe {
                    counter,
                    metric,
                    cpu,
                    socket,
                    report_cpu,
                    timed,
                    scale,
                });
            }
            Ok(Outcome::Absent) => {}
            Ok(Outcome::Unsupported) => {
                self.unsupported.entry(metric).or_default().push(cpu);
            }
            Err(e) => {
                self.attempted += 1;
                eprintln!(
                    "libgreen: {}: cannot open {metric} on cpu {cpu}: {e}",
                    self.bundle
                );
            }
        }
    }

    fn finish(self) -> Result<Self, BoxErr> {
        for (metric, cpus) in &self.unsupported {
            eprintln!(
                "libgreen: {}: {metric} is not supported on cpus {}; they are omitted from {metric}",
                self.bundle,
                fmt_cpus(cpus)
            );
        }
        if self.probes.is_empty() {
            return Err(format!("{}: no counters could be opened", self.bundle).into());
        }
        if self.probes.len() < self.attempted {
            eprintln!(
                "libgreen: {}: opened {}/{} counters",
                self.bundle,
                self.probes.len(),
                self.attempted
            );
        }
        Ok(self)
    }

    fn enable(&mut self) -> Result<(), BoxErr> {
        for p in &mut self.probes {
            p.counter.enable()?;
        }
        Ok(())
    }

    fn disable(&mut self) -> Result<(), BoxErr> {
        for p in &mut self.probes {
            p.counter.disable()?;
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<(), BoxErr> {
        for p in &mut self.probes {
            p.counter.reset()?;
        }
        Ok(())
    }

    fn read(&mut self) -> Result<Vec<Sample>, BoxErr> {
        let mut out = Vec::with_capacity(self.probes.len());
        for p in &mut self.probes {
            let raw = if p.timed {
                let r = p.counter.read_count_and_time()?;
                if r.time_running < r.time_enabled {
                    let pct = if r.time_enabled > 0 {
                        r.time_running as f64 * 100.0 / r.time_enabled as f64
                    } else {
                        0.0
                    };
                    eprintln!(
                        "libgreen: {}: {} on cpu {} was multiplexed (scheduled {:.1}% of enabled time); \
                         count is underestimated",
                        self.bundle, p.metric, p.cpu, pct
                    );
                }
                r.count
            } else {
                p.counter.read()?
            };
            let value = if p.scale == 1.0 {
                raw.to_string()
            } else {
                format!("{:.3}", raw as f64 * p.scale)
            };
            out.push(Sample {
                metric: p.metric,
                socket: p.socket,
                cpu: p.report_cpu.then_some(p.cpu),
                value,
            });
        }
        Ok(out)
    }
}

fn timed_format() -> ReadFormat {
    ReadFormat::TOTAL_TIME_ENABLED | ReadFormat::TOTAL_TIME_RUNNING
}

fn plain(r: std::io::Result<Counter>) -> Opened {
    match r {
        Ok(c) => Ok(Outcome::Ready(c, 1.0)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Outcome::Unsupported),
        Err(e) => Err(e.into()),
    }
}

fn is_not_found(e: &BoxErr) -> bool {
    e.downcast_ref::<std::io::Error>()
        .map_or(false, |io| io.kind() == std::io::ErrorKind::NotFound)
}

fn build_dynamic(pmu: &str, event: &str, cpu: usize, require_scale: bool) -> Opened {
    let mut b = Dynamic::builder(pmu)?;
    if let Err(e) = b.event(event) {
        let e: BoxErr = e.into();
        return if is_not_found(&e) {
            Ok(Outcome::Absent)
        } else {
            Err(e)
        };
    }
    let scale = match b.scale()? {
        Some(s) => s,
        None if require_scale => return Err(format!("{event} has no scale").into()),
        None => 1.0,
    };
    let built = b.build()?;
    let counter = Builder::new(built)
        .one_cpu(cpu)
        .any_pid()
        .exclude_kernel(false)
        .exclude_hv(false)
        .build()?;
    Ok(Outcome::Ready(counter, scale))
}

macro_rules! delegate_probes {
    () => {
        fn enable(&mut self) -> Result<(), BoxErr> {
            self.0.enable()
        }
        fn disable(&mut self) -> Result<(), BoxErr> {
            self.0.disable()
        }
        fn reset(&mut self) -> Result<(), BoxErr> {
            self.0.reset()
        }
        fn read(&mut self) -> Result<Vec<Sample>, BoxErr> {
            self.0.read()
        }
    };
}

#[derive(Default)]
pub struct TimeBundle {
    start: Option<Instant>,
    end: Option<Instant>,
}

impl Bundle for TimeBundle {
    fn enable(&mut self) -> Result<(), BoxErr> {
        self.end = None;
        self.start = Some(Instant::now());
        Ok(())
    }

    fn disable(&mut self) -> Result<(), BoxErr> {
        self.end = Some(Instant::now());
        Ok(())
    }

    fn reset(&mut self) -> Result<(), BoxErr> {
        self.start = None;
        self.end = None;
        Ok(())
    }

    fn read(&mut self) -> Result<Vec<Sample>, BoxErr> {
        match (self.start, self.end) {
            (Some(s), Some(e)) => Ok(vec![Sample {
                metric: "time",
                socket: None,
                cpu: None,
                value: e.duration_since(s).as_micros().to_string(),
            }]),
            _ => Err("time bundle read before it was enabled and disabled".into()),
        }
    }
}

const RAPL_EVENTS: &[(&str, &str)] = &[
    ("energy-pkg", "pkg"),
    ("energy-cores", "cores"),
    ("energy-gpu", "gpu"),
    ("energy-ram", "ram"),
    ("energy-psys", "psys"),
];

pub struct RaplBundle(ProbeSet);

impl RaplBundle {
    pub fn new(cpus: &[usize]) -> Result<Self, BoxErr> {
        let pkg_cpus = pmu_cpus("power", Scope::Package, cpus);
        let mut set = ProbeSet::new("rapl");
        for &cpu in &pkg_cpus {
            for &(event, column) in RAPL_EVENTS {
                set.add(column, cpu, false, false, || {
                    build_dynamic("power", event, cpu, true)
                });
            }
        }
        Ok(Self(set.finish()?))
    }
}

impl Bundle for RaplBundle {
    delegate_probes!();
}

pub struct CyclesBundle(ProbeSet);

impl CyclesBundle {
    pub fn new(cpus: &[usize]) -> Result<Self, BoxErr> {
        let mut set = ProbeSet::new("cycles");
        for &cpu in cpus {
            set.add("cycles", cpu, true, true, || {
                plain(
                    Builder::new(Hardware::CPU_CYCLES)
                        .read_format(timed_format())
                        .one_cpu(cpu)
                        .any_pid()
                        .exclude_kernel(false)
                        .exclude_hv(false)
                        .build(),
                )
            });
        }
        Ok(Self(set.finish()?))
    }
}

impl Bundle for CyclesBundle {
    delegate_probes!();
}

const L1D_MISS: Cache = Cache {
    which: CacheId::L1D,
    operation: CacheOp::READ,
    result: CacheResult::MISS,
};
const L1I_MISS: Cache = Cache {
    which: CacheId::L1I,
    operation: CacheOp::READ,
    result: CacheResult::MISS,
};
const LLC_MISS: Cache = Cache {
    which: CacheId::LL,
    operation: CacheOp::READ,
    result: CacheResult::MISS,
};

#[derive(Clone, Copy)]
enum MissEvent {
    L1d,
    L1i,
    Llc,
    Branch,
}

impl MissEvent {
    const ALL: [MissEvent; 4] = [
        MissEvent::L1d,
        MissEvent::L1i,
        MissEvent::Llc,
        MissEvent::Branch,
    ];

    fn name(&self) -> &'static str {
        match self {
            MissEvent::L1d => "l1d_misses",
            MissEvent::L1i => "l1i_misses",
            MissEvent::Llc => "llc_misses",
            MissEvent::Branch => "branch_misses",
        }
    }

    fn build_counter(&self, cpu: usize) -> std::io::Result<Counter> {
        match self {
            MissEvent::L1d => Builder::new(L1D_MISS),
            MissEvent::L1i => Builder::new(L1I_MISS),
            MissEvent::Llc => Builder::new(LLC_MISS),
            MissEvent::Branch => Builder::new(Hardware::BRANCH_MISSES),
        }
        .read_format(timed_format())
        .one_cpu(cpu)
        .any_pid()
        .exclude_kernel(false)
        .exclude_hv(false)
        .build()
    }
}

pub struct MissesBundle(ProbeSet);

impl MissesBundle {
    pub fn new(cpus: &[usize]) -> Result<Self, BoxErr> {
        let mut set = ProbeSet::new("misses");
        for event in MissEvent::ALL {
            for &cpu in cpus {
                set.add(event.name(), cpu, true, true, || {
                    plain(event.build_counter(cpu))
                });
            }
        }
        Ok(Self(set.finish()?))
    }
}

impl Bundle for MissesBundle {
    delegate_probes!();
}

const CORE_EVENTS: &[(&str, &str)] = &[
    ("c1-residency", "c1_core_residency"),
    ("c3-residency", "c3_core_residency"),
    ("c6-residency", "c6_core_residency"),
    ("c7-residency", "c7_core_residency"),
];
const PKG_EVENTS: &[(&str, &str)] = &[
    ("c2-residency", "c2_pkg_residency"),
    ("c3-residency", "c3_pkg_residency"),
    ("c6-residency", "c6_pkg_residency"),
    ("c8-residency", "c8_pkg_residency"),
    ("c10-residency", "c10_pkg_residency"),
];

pub struct CStateBundle(ProbeSet);

impl CStateBundle {
    pub fn new(cpus: &[usize], package_cpus: &[usize]) -> Result<Self, BoxErr> {
        let core_cpus = pmu_cpus("cstate_core", Scope::Core, cpus);
        let pkg_cpus = pmu_cpus("cstate_pkg", Scope::Package, package_cpus);
        let mut set = ProbeSet::new("cstates");

        for &cpu in &core_cpus {
            for &(event, column) in CORE_EVENTS {
                set.add(column, cpu, true, false, || {
                    build_dynamic("cstate_core", event, cpu, false)
                });
            }
        }
        for &cpu in &pkg_cpus {
            for &(event, column) in PKG_EVENTS {
                set.add(column, cpu, false, false, || {
                    build_dynamic("cstate_pkg", event, cpu, false)
                });
            }
        }
        Ok(Self(set.finish()?))
    }
}

impl Bundle for CStateBundle {
    delegate_probes!();
}

