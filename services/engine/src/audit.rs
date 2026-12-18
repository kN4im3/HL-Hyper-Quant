//! Append-only JSONL audit log: every decision, order, answer, fill and reconciliation.
//!
//! One line per event: `{"ts":…,"kind":"…",…}`. It is the first place to look when asking
//! "why did the engine do that?", and is flushed per line so it survives a crash.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Map, Value};

pub struct Audit {
    out: Option<BufWriter<File>>,
}

impl Audit {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        Ok(Self { out: Some(BufWriter::new(f)) })
    }

    /// Discards everything (tests).
    pub fn null() -> Self {
        Self { out: None }
    }

    pub fn log(&mut self, ts: u64, kind: &str, fields: Value) {
        let Some(out) = self.out.as_mut() else { return };
        let mut m = Map::new();
        m.insert("ts".into(), ts.into());
        m.insert("kind".into(), kind.into());
        match fields {
            Value::Object(o) => m.extend(o),
            Value::Null => {}
            other => {
                m.insert("data".into(), other);
            }
        }
        let line = Value::Object(m).to_string();
        if let Err(e) = writeln!(out, "{line}").and_then(|_| out.flush()) {
            tracing::error!(error = %e, "audit log write failed");
        }
    }
}
