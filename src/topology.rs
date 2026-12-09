use std::collections::{BTreeSet, HashSet};
use std::fs;

#[derive(Clone, Copy)]
pub enum Scope {
    Package,
    Core,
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

/// CPUs that observe the measurement: all CPUs of `LG_SOCKETS` if set,
/// otherwise the calling thread's affinity mask.
pub fn resolve_observed_cpus() -> Result<Vec<usize>, String> {
    match std::env::var("LG_SOCKETS") {
        Ok(v) if !v.trim().is_empty() => {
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
                return Err(format!(
                    "LG_SOCKETS: no online CPUs for socket(s) {missing:?}"
                ));
            }
            Ok(cpus)
        }
        _ => match affinity::get_thread_affinity() {
            Ok(c) if !c.is_empty() => Ok(c),
            Ok(_) => Err("thread affinity mask is empty".to_string()),
            Err(e) => {
                eprintln!("libgreen: cannot read thread affinity ({e}); using all online CPUs");
                Ok(online_cpus())
            }
        },
    }
}

/// One CPU per PMU domain (from the PMU's `cpumask`), restricted to domains
/// that overlap the observed CPUs.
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
