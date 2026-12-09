//! Limits on how often, how much and at what cost a connection may be used.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Limits {
    pub calls_per_minute: u32,
    pub calls_per_day: u32,
    /// Stop calling once this much was spent today (in the currency of the
    /// prices below). Needs both prices.
    pub max_cost_per_day: Option<f64>,
    /// Price per million input tokens.
    pub input_cost_per_mtok: Option<f64>,
    /// Price per million output tokens.
    pub output_cost_per_mtok: Option<f64>,
    /// Longest prompt (system text and question together) that may be sent.
    pub max_prompt_chars: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { calls_per_minute: 10, calls_per_day: 500, max_cost_per_day: None, input_cost_per_mtok: None, output_cost_per_mtok: None, max_prompt_chars: 8000 }
    }
}

impl Limits {
    pub fn validate(&self) -> Result<(), String> {
        if self.calls_per_minute == 0 || self.calls_per_day == 0 {
            return Err("call limits must be at least 1".into());
        }
        if self.max_prompt_chars < 100 {
            return Err("the prompt limit must be at least 100 characters".into());
        }
        for (name, v) in [("max_cost_per_day", self.max_cost_per_day), ("input_cost_per_mtok", self.input_cost_per_mtok), ("output_cost_per_mtok", self.output_cost_per_mtok)] {
            if let Some(v) = v {
                if !v.is_finite() || v < 0.0 {
                    return Err(format!("`{name}` must be a number of 0 or more"));
                }
            }
        }
        if self.max_cost_per_day.is_some() && (self.input_cost_per_mtok.is_none() || self.output_cost_per_mtok.is_none()) {
            return Err("a daily cost limit needs the input and output prices per million tokens".into());
        }
        Ok(())
    }

    pub fn cost(&self, input_tokens: u64, output_tokens: u64) -> f64 {
        self.input_cost_per_mtok.unwrap_or(0.0) * input_tokens as f64 / 1e6 + self.output_cost_per_mtok.unwrap_or(0.0) * output_tokens as f64 / 1e6
    }
}

/// What a connection has used. Kept in memory by the server, so it starts
/// again from zero when the server restarts.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Usage {
    #[serde(skip)]
    recent: VecDeque<u64>,
    /// The day (days since 1970, UTC) the daily counts are for.
    pub day: u64,
    pub calls_today: u32,
    pub cost_today: f64,
    pub tokens_today: u64,
    pub calls_total: u64,
    pub failures_total: u64,
    pub last_error: Option<String>,
}

impl Usage {
    fn roll(&mut self, now: u64) {
        let day = now / 86_400;
        if day != self.day {
            self.day = day;
            self.calls_today = 0;
            self.cost_today = 0.0;
            self.tokens_today = 0;
        }
        while self.recent.front().map_or(false, |&t| t + 60 <= now) {
            self.recent.pop_front();
        }
    }

    /// Seconds until the per-minute limit has room for another call (0 = now).
    pub fn minute_wait(&mut self, limits: &Limits, now: u64) -> u64 {
        self.roll(now);
        if (self.recent.len() as u32) < limits.calls_per_minute {
            return 0;
        }
        self.recent.front().map_or(0, |&t| (t + 60).saturating_sub(now).max(1))
    }

    /// Takes a slot for one call at `now` (seconds since 1970), or says why not.
    pub fn admit(&mut self, limits: &Limits, prompt_chars: usize, now: u64) -> Result<(), String> {
        self.roll(now);
        if prompt_chars > limits.max_prompt_chars {
            return Err(format!("the prompt is {prompt_chars} characters, over this connection's limit of {}", limits.max_prompt_chars));
        }
        if self.recent.len() as u32 >= limits.calls_per_minute {
            return Err(format!("this connection's limit of {} calls a minute is used up", limits.calls_per_minute));
        }
        if self.calls_today >= limits.calls_per_day {
            return Err(format!("this connection's limit of {} calls a day is used up", limits.calls_per_day));
        }
        if let Some(max) = limits.max_cost_per_day {
            if self.cost_today >= max {
                return Err(format!("this connection's daily cost limit of {max} is used up"));
            }
        }
        self.recent.push_back(now);
        self.calls_today += 1;
        self.calls_total += 1;
        Ok(())
    }

    pub fn record(&mut self, limits: &Limits, result: Result<(u64, u64), String>) {
        match result {
            Ok((i, o)) => {
                self.cost_today += limits.cost(i, o);
                self.tokens_today += i + o;
                self.last_error = None;
            }
            Err(e) => {
                self.failures_total += 1;
                self.last_error = Some(e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minute_and_day_limits() {
        let l = Limits { calls_per_minute: 2, calls_per_day: 3, ..Limits::default() };
        let mut u = Usage::default();
        let t = 1_000_000;
        assert!(u.admit(&l, 10, t).is_ok());
        assert!(u.admit(&l, 10, t + 1).is_ok());
        assert!(u.admit(&l, 10, t + 2).unwrap_err().contains("a minute"));
        assert!(u.admit(&l, 10, t + 61).is_ok());
        assert!(u.admit(&l, 10, t + 200).unwrap_err().contains("a day"));
        // A new UTC day starts the daily count again.
        assert!(u.admit(&l, 10, t + 86_400).is_ok());
    }

    #[test]
    fn cost_limit_and_prompt_length() {
        let l = Limits { max_cost_per_day: Some(0.01), input_cost_per_mtok: Some(3.0), output_cost_per_mtok: Some(15.0), ..Limits::default() };
        assert!(l.validate().is_ok());
        let mut u = Usage::default();
        assert!(u.admit(&l, 20_000, 0).unwrap_err().contains("characters"));
        u.admit(&l, 10, 0).unwrap();
        u.record(&l, Ok((1000, 1000))); // 0.003 + 0.015
        assert!(u.admit(&l, 10, 1).unwrap_err().contains("cost"));
        assert!(Limits { max_cost_per_day: Some(1.0), ..Limits::default() }.validate().is_err());
        assert!(Limits { calls_per_minute: 0, ..Limits::default() }.validate().is_err());
    }
}
