// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Progress of a job phase and its estimated time of arrival.

use crate::protocol::{JobPhase, JobProgress};
use parking_lot::Mutex;
use std::{collections::VecDeque, time::Instant};

/// The number of recent samples the transfer rate is estimated from.
const WINDOW_LEN: usize = 64;

pub struct Progress(Mutex<State>);

struct Sample {
    at: Instant,
    bytes_done: u64,
}

#[derive(Default)]
struct State {
    phase: JobPhase,
    bytes_done: u64,
    bytes_total: u64,
    window: VecDeque<Sample>,
}

impl Progress {
    pub fn new(bytes_total: u64) -> Self {
        Self(Mutex::new(State {
            bytes_total,
            ..State::default()
        }))
    }

    pub fn start(&self, phase: JobPhase) {
        let mut state = self.0.lock();
        state.phase = phase;
        state.bytes_done = 0;
        state.window.clear();
        state.sample();
    }

    pub fn advance(&self, bytes: u64) {
        let mut state = self.0.lock();
        state.bytes_done += bytes;
        state.sample();
    }

    pub fn get(&self) -> JobProgress {
        let state = self.0.lock();
        JobProgress {
            phase: state.phase,
            bytes_done: state.bytes_done,
            bytes_total: state.bytes_total,
            eta_seconds: state.eta_seconds(),
        }
    }
}

impl State {
    fn sample(&mut self) {
        if self.window.len() == WINDOW_LEN {
            self.window.pop_front();
        }
        self.window.push_back(Sample {
            at: Instant::now(),
            bytes_done: self.bytes_done,
        });
    }

    /// Extrapolates the rate over the window to the remaining bytes,
    /// rounded to whole seconds.
    fn eta_seconds(&self) -> Option<u64> {
        let (first, last) = (self.window.front()?, self.window.back()?);
        let millis = last.at.duration_since(first.at).as_millis();
        let rate = u128::from(last.bytes_done - first.bytes_done) * 1000;
        let remaining = u128::from(self.bytes_total.saturating_sub(self.bytes_done));
        (remaining * millis + rate / 2)
            .checked_div(rate)
            .map(|secs| u64::try_from(secs).unwrap_or(u64::MAX))
    }
}
