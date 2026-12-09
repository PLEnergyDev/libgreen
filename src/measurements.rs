use crate::bundles::{Bundle, BundleConfig, Sample};
use crate::topology::resolve_observed_cpus;
use std::error::Error;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct MeasurementContext {
    bundles: Vec<Box<dyn Bundle>>,
    output_path: PathBuf,
}

const HEADER: &[&str] = &["ended", "metric", "socket", "cpu", "value"];

pub fn measure_start() -> *mut MeasurementContext {
    let config = BundleConfig::from_env();

    let cpus = match resolve_observed_cpus() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("libgreen: {}", e);
            return std::ptr::null_mut();
        }
    };

    let mut bundles = match config.create_bundles(&cpus) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("libgreen: failed to initialise bundles: {}", e);
            return std::ptr::null_mut();
        }
    };

    for bundle in &mut bundles {
        if let Err(e) = bundle.reset() {
            eprintln!("libgreen: failed to reset counters: {}", e);
            return std::ptr::null_mut();
        }
    }

    // Reverse order: the time bundle (first in the vec) starts last, so the
    // cost of enabling the counters is outside the timed window.
    for bundle in bundles.iter_mut().rev() {
        if let Err(e) = bundle.enable() {
            eprintln!("libgreen: failed to enable counters: {}", e);
            return std::ptr::null_mut();
        }
    }

    let output_path = std::env::var_os("LG_OUTPUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("measurements.csv"));

    Box::into_raw(Box::new(MeasurementContext {
        bundles,
        output_path,
    }))
}

pub fn measure_stop(state: *mut MeasurementContext) {
    if state.is_null() {
        eprintln!("libgreen: measure_stop called with null context");
        return;
    }

    let mut state = unsafe { Box::from_raw(state) };

    // Forward order: the time bundle (first) stops before any counter is disabled.
    for bundle in &mut state.bundles {
        if let Err(e) = bundle.disable() {
            eprintln!("libgreen: failed to disable counters: {}", e);
        }
    }

    let mut samples: Vec<Sample> = Vec::new();
    for bundle in &mut state.bundles {
        match bundle.read() {
            Ok(readings) => samples.extend(readings),
            Err(e) => eprintln!("libgreen: failed to read bundle: {}", e),
        }
    }

    let ended = chrono::Utc::now().timestamp_micros();

    if let Err(e) = write_to_csv(&samples, ended, &state.output_path) {
        eprintln!("libgreen: failed to write measurements: {}", e);
    }
}

fn write_to_csv(samples: &[Sample], ended: i64, path: &Path) -> Result<(), Box<dyn Error>> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let needs_header = file.metadata()?.len() == 0;

    let mut buf: Vec<u8> = Vec::new();
    {
        let mut wtr = csv::WriterBuilder::new()
            .has_headers(false)
            .from_writer(&mut buf);
        if needs_header {
            wtr.write_record(HEADER)?;
        }
        let ended = ended.to_string();
        for s in samples {
            let socket = s.socket.map(|v| v.to_string()).unwrap_or_default();
            let cpu = s.cpu.map(|v| v.to_string()).unwrap_or_default();
            wtr.write_record([ended.as_str(), s.metric, &socket, &cpu, &s.value])?;
        }
        wtr.flush()?;
    }
    file.write_all(&buf)?;
    Ok(())
}

