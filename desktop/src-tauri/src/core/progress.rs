use crate::core::models::{MigrationProgress, ProgressPhase};
use std::time::{Duration, Instant};

const THROTTLE_INTERVAL: Duration = Duration::from_millis(65);
const MAX_RECENT_BATCH: usize = 30;

pub struct ProgressTracker<F>
where
    F: FnMut(MigrationProgress),
{
    started_at: Instant,
    last_emit: Option<Instant>,
    phase: ProgressPhase,
    phase_start_pct: f64,
    phase_end_pct: f64,
    total_files: u64,
    completed_files: u64,
    total_bytes: u64,
    completed_bytes: u64,
    current_item: Option<String>,
    pending_items: Vec<String>,
    max_percent_emitted: u8,
    callback: F,
}

impl<F> ProgressTracker<F>
where
    F: FnMut(MigrationProgress),
{
    pub fn new(initial_phase: ProgressPhase, callback: F) -> Self {
        let mut tracker = Self {
            started_at: Instant::now(),
            last_emit: None,
            phase: initial_phase,
            phase_start_pct: 0.0,
            phase_end_pct: 2.0,
            total_files: 0,
            completed_files: 0,
            total_bytes: 0,
            completed_bytes: 0,
            current_item: None,
            pending_items: Vec::new(),
            max_percent_emitted: 0,
            callback,
        };
        tracker.emit_now();
        tracker
    }

    pub fn set_totals(&mut self, total_files: u64, total_bytes: u64) {
        self.total_files = total_files;
        self.total_bytes = total_bytes;
    }

    pub fn enter_phase_with_totals(
        &mut self,
        phase: ProgressPhase,
        start_pct: f64,
        end_pct: f64,
        total_files: u64,
        total_bytes: u64,
        current_item: Option<String>,
    ) {
        self.phase = phase;
        self.phase_start_pct = start_pct.clamp(0.0, 100.0);
        self.phase_end_pct = end_pct.clamp(self.phase_start_pct, 100.0);
        self.completed_files = 0;
        self.completed_bytes = 0;
        self.total_files = total_files;
        self.total_bytes = total_bytes;
        if current_item.is_some() {
            self.current_item = current_item;
        }
        self.emit_now();
    }

    pub fn set_phase(&mut self, phase: ProgressPhase, current_item: Option<String>) {
        self.phase = phase;
        if current_item.is_some() {
            self.current_item = current_item;
        }
        self.emit_if_due();
    }

    pub fn enter_phase(
        &mut self,
        phase: ProgressPhase,
        start_pct: f64,
        end_pct: f64,
        reset_phase_counters: bool,
        current_item: Option<String>,
    ) {
        self.phase = phase;
        self.phase_start_pct = start_pct.clamp(0.0, 100.0);
        self.phase_end_pct = end_pct.clamp(self.phase_start_pct, 100.0);
        if reset_phase_counters {
            self.completed_files = 0;
            self.completed_bytes = 0;
        }
        if current_item.is_some() {
            self.current_item = current_item;
        }
        self.emit_now();
    }

    pub fn set_current_item(&mut self, item: impl Into<String>) {
        self.current_item = Some(item.into());
        self.emit_if_due();
    }

    pub fn advance_bytes(&mut self, delta_bytes: u64) {
        self.completed_bytes = self.completed_bytes.saturating_add(delta_bytes);
        if self.total_bytes > 0 && self.completed_bytes > self.total_bytes {
            self.total_bytes = self.completed_bytes;
        }
        self.emit_if_due();
    }

    pub fn complete_file(&mut self, item: impl Into<String>, extra_bytes: u64) {
        let label = item.into();
        self.completed_files = self.completed_files.saturating_add(1);
        if self.completed_files > self.total_files {
            self.total_files = self.completed_files;
        }
        if extra_bytes > 0 {
            self.completed_bytes = self.completed_bytes.saturating_add(extra_bytes);
            if self.total_bytes > 0 && self.completed_bytes > self.total_bytes {
                self.total_bytes = self.completed_bytes;
            }
        }
        self.current_item = Some(label.clone());
        if self.pending_items.len() >= MAX_RECENT_BATCH {
            self.pending_items.remove(0);
        }
        self.pending_items.push(label);

        if self.completed_files >= self.total_files || self.is_due() {
            self.emit_now();
        }
    }

    pub fn finish(&mut self) {
        self.completed_files = self.total_files;
        self.completed_bytes = self.total_bytes;
        self.phase_start_pct = 100.0;
        self.phase_end_pct = 100.0;
        let elapsed_ms = self.started_at.elapsed().as_millis() as u64;
        let recent_items = std::mem::take(&mut self.pending_items);
        let payload = MigrationProgress {
            phase: self.phase,
            current_item: self.current_item.clone(),
            completed_files: self.completed_files,
            total_files: self.total_files,
            remaining_files: 0,
            completed_bytes: self.completed_bytes,
            total_bytes: self.total_bytes,
            percent: 100,
            elapsed_ms,
            eta_seconds: Some(0),
            recent_items,
        };
        self.last_emit = Some(Instant::now());
        (self.callback)(payload);
    }

    fn is_due(&self) -> bool {
        self.last_emit
            .is_none_or(|last| last.elapsed() >= THROTTLE_INTERVAL)
    }

    fn emit_if_due(&mut self) {
        if self.is_due() {
            self.emit_now();
        }
    }

    fn phase_fraction(&self) -> f64 {
        if self.total_bytes > 0 {
            let byte_ratio = (self.completed_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0);
            if self.total_files > 0 {
                let file_ratio =
                    (self.completed_files as f64 / self.total_files as f64).clamp(0.0, 1.0);
                // Blend 80% byte progress + 20% file count progress so tiny-file directories
                // and huge SQLite DBs both move smoothly.
                (byte_ratio * 0.8 + file_ratio * 0.2).clamp(0.0, 1.0)
            } else {
                byte_ratio
            }
        } else if self.total_files > 0 {
            (self.completed_files as f64 / self.total_files as f64).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    fn emit_now(&mut self) {
        let elapsed = self.started_at.elapsed();
        let elapsed_ms = elapsed.as_millis() as u64;
        let phase_frac = self.phase_fraction();
        let overall_pct = (self.phase_start_pct
            + (self.phase_end_pct - self.phase_start_pct) * phase_frac)
            .clamp(0.0, 99.9);
        let raw_percent = overall_pct.round().clamp(0.0, 99.0) as u8;
        let percent = raw_percent.max(self.max_percent_emitted);
        self.max_percent_emitted = percent;

        let effective_pct = overall_pct.max(percent as f64);
        let eta_seconds = if elapsed_ms >= 350 && effective_pct >= 2.0 {
            let frac = effective_pct / 100.0;
            let remaining_secs = (elapsed.as_secs_f64() * (1.0 - frac)) / frac;
            if remaining_secs.is_finite() && remaining_secs >= 0.0 {
                Some(remaining_secs.ceil() as u64)
            } else {
                None
            }
        } else {
            None
        };

        let recent_items = std::mem::take(&mut self.pending_items);
        let payload = MigrationProgress {
            phase: self.phase,
            current_item: self.current_item.clone(),
            completed_files: self.completed_files,
            total_files: self.total_files,
            remaining_files: self.total_files.saturating_sub(self.completed_files),
            completed_bytes: self.completed_bytes,
            total_bytes: self.total_bytes,
            percent,
            elapsed_ms,
            eta_seconds,
            recent_items,
        };
        self.last_emit = Some(Instant::now());
        (self.callback)(payload);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_emits_monotonic_percentages_and_remaining_counts() {
        let mut events = Vec::new();
        {
            let mut tracker = ProgressTracker::new(ProgressPhase::Scanning, |p| events.push(p));
            tracker.set_totals(4, 400);
            tracker.enter_phase(ProgressPhase::Staging, 5.0, 50.0, true, None);
            tracker.advance_bytes(100);
            tracker.complete_file("a.txt", 0);
            tracker.advance_bytes(100);
            tracker.complete_file("b.txt", 0);
            tracker.advance_bytes(200);
            tracker.complete_file("c.txt", 0);
            tracker.complete_file("d.txt", 0);
            tracker.enter_phase(ProgressPhase::Verifying, 95.0, 100.0, false, None);
            tracker.finish();
        }
        assert!(events.len() >= 4);
        assert_eq!(events.last().unwrap().percent, 100);
        assert_eq!(events.last().unwrap().remaining_files, 0);
        assert_eq!(events.last().unwrap().eta_seconds, Some(0));
        for pair in events.windows(2) {
            assert!(pair[1].percent >= pair[0].percent);
        }
    }
}
