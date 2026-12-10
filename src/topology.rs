use std::collections::{BTreeSet, HashSet};
use std::fs;

#[derive(Clone, Copy)]
pub enum Scope {
    Package,
    Core,
}

/// What a measurement observes.
/// `cpus`: per-CPU metrics (cycles, misses, cstate_core).
/// `package_cpus`: CPUs defining which packages are observed (RAPL, cstate_pkg).
pub struct Observed {
    pub cpus: Vec<usize>,
    pub package_cpus: Vec<usize>,
}

pub fn parse_cpulist(s: &str) -> Vec<usize> {
    s.trim()
        .split(',')
        .filter(|p| !p.trim().is_empty())
        .flat_map(|p| match p.trim().split_once('-') {
            Some((a, b)) => {
                let a: usize = a.parse().unwrap_or(1);
                let b: usize = b.parse().unwrap_or(0);
                (a..=b).collect::<Vec<usize>>()
            }
            None => p.trim().parse::<usize>().into_iter().collect(),
        })
        .collect()
}

pub fn online_cpus() -> Vec<usize> {
    fs::read_to_string("/sys/devices/system/cpu/online")
        .map(|s| parse_cpulist(&s))
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| (0..num_cpus::get()).collect())
}

pub fn socket_of(cpu: usize) -> Option<usize> {
    fs::read_to_string(format!(
        "/sys/devices/system/cpu/cpu{cpu}/topology/physical_package_id"
    ))
    .ok()?
    .trim()
    .parse()
    .ok()
}

fn domain_cpus(cpu: usize, scope: Scope) -> HashSet<usize> {
    let (file, kind) = match scope {
        Scope::Package => ("package_cpus_list", "package"),
        Scope::Core => ("core_cpus_list", "core"),
    };
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/{file}");
    match fs::read_to_string(&path) {
        Ok(s) => parse_cpulist(&s).into_iter().collect(),
        Err(e) => {
            eprintln!(
                "libgreen: cannot read {path}: {e}; treating cpu{cpu} as its own {kind}, \
                 domains whose representative cpu is not observed may be dropped"
            );
            HashSet::from([cpu])
        }
    }
}

fn sorted_unique(mut v: Vec<usize>) -> Vec<usize> {
    v.sort_unstable();
    v.dedup();
    v
}

fn socket_cpus_from_env() -> Result<Option<Vec<usize>>, String> {
    let Ok(v) = std::env::var("LG_SOCKETS") else {
        return Ok(None);
    };
    if v.trim().is_empty() {
        return Ok(None);
    }
    let mut wanted = BTreeSet::new();
    for tok in v.split(',') {
        let tok = tok.trim();
        let id: usize = tok
            .parse()
            .map_err(|_| format!("LG_SOCKETS: invalid socket id '{tok}'"))?;
        wanted.insert(id);
    }
    let mut found = BTreeSet::new();
    let cpus: Vec<usize> = online_cpus()
        .into_iter()
        .filter(|&c| match socket_of(c) {
            Some(s) if wanted.contains(&s) => {
                found.insert(s);
                true
            }
            _ => false,
        })
        .collect();
    let missing: Vec<_> = wanted.difference(&found).collect();
    if !missing.is_empty() {
        return Err(format!("LG_SOCKETS: no online CPUs for socket(s) {missing:?}"));
    }
    Ok(Some(sorted_unique(cpus)))
}

fn cpus_from_env() -> Result<Option<Vec<usize>>, String> {
    let Ok(v) = std::env::var("LG_CPUS") else {
        return Ok(None);
    };
    if v.trim().is_empty() {
        return Ok(None);
    }
    let cpus = sorted_unique(parse_cpulist(&v));
    if cpus.is_empty() {
        return Err(format!("LG_CPUS: invalid cpu list '{v}'"));
    }
    let online: HashSet<usize> = online_cpus().into_iter().collect();
    if let Some(bad) = cpus.iter().find(|c| !online.contains(c)) {
        return Err(format!("LG_CPUS: cpu {bad} is not online"));
    }
    Ok(Some(cpus))
}

pub fn resolve_observed() -> Result<Observed, String> {
    let socket_cpus = socket_cpus_from_env()?;
    let env_cpus = cpus_from_env()?;

    if let (Some(cpus), Some(sockets)) = (&env_cpus, &socket_cpus) {
        let allowed: HashSet<usize> = sockets.iter().copied().collect();
        if let Some(bad) = cpus.iter().find(|c| !allowed.contains(c)) {
            return Err(format!("LG_CPUS: cpu {bad} is not in the sockets given by LG_SOCKETS"));
        }
    }

    let cpus = match (&env_cpus, &socket_cpus) {
        (Some(c), _) => c.clone(),
        (None, Some(s)) => s.clone(),
        (None, None) => match affinity::get_thread_affinity() {
            Ok(c) if !c.is_empty() => sorted_unique(c),
            Ok(_) => return Err("thread affinity mask is empty".to_string()),
            Err(e) => {
                eprintln!("libgreen: cannot read thread affinity ({e}); using all online CPUs");
                online_cpus()
            }
        },
    };
    let package_cpus = socket_cpus.unwrap_or_else(|| cpus.clone());

    Ok(Observed { cpus, package_cpus })
}

/// One CPU per PMU domain (from the PMU's `cpumask`), restricted to domains
/// that overlap `observed`.
pub fn pmu_cpus(pmu: &str, scope: Scope, observed: &[usize]) -> Vec<usize> {
    let obs: HashSet<usize> = observed.iter().copied().collect();
    let path = format!("/sys/bus/event_source/devices/{pmu}/cpumask");
    let mask = match fs::read_to_string(&path) {
        Ok(s) => parse_cpulist(&s),
        Err(e) => {
            eprintln!("libgreen: cannot read {path}: {e}");
            return Vec::new();
        }
    };
    mask.into_iter()
        .filter(|&c| !domain_cpus(c, scope).is_disjoint(&obs))
        .collect()
}

