//! Display module for:
//! - AK400 DIGITAL & DIGITAL SE
//! - AK500 DIGITAL
//! - AK500S DIGITAL & DIGITAL SE
//! - AK620 DIGITAL & DIGITAL SE

use super::{device_error, Mode};
use crate::{devices::AUTO_MODE_INTERVAL, monitor::cpu::Cpu};
use hidapi::{HidApi, HidDevice};
use std::{
    collections::VecDeque,
    thread::sleep,
    time::{Duration, Instant},
};

pub const DEFAULT_MODE: Mode = Mode::CpuTemperature;
pub const TEMP_LIMIT_C: u8 = 90;
pub const TEMP_LIMIT_F: u8 = 194;

struct Samples {
    count: usize,
    history: VecDeque<(f32, f64)>,
}

impl Samples {
    fn new(count: usize) -> Self {
        assert!(count > 0);
        Self {
            count,
            history: VecDeque::with_capacity(count),
        }
    }

    fn push(&mut self, temp: f32, usage: f64) -> (f32, f64) {
        if self.history.len() == self.count {
            self.history.pop_front();
        }
        self.history.push_back((temp, usage));
        let (temp_sum, usage_sum) = self
            .history
            .iter()
            .fold((0.0, 0.0), |(t, u), &(temp, usage)| (t + temp, u + usage));
        (temp_sum / self.history.len() as f32, usage_sum / self.history.len() as f64)
    }
}

#[derive(Clone, Copy)]
pub enum Smoothing {
    MovingAverage(usize),
    Exponential(f64),
}

impl Smoothing {
    pub fn enabled(self) -> bool {
        !matches!(self, Self::MovingAverage(1) | Self::Exponential(1.0))
    }
}

enum Filter {
    MovingAverage(Samples),
    Exponential { alpha: f64, last: Option<(f32, f64)> },
}

impl Filter {
    fn new(smoothing: Smoothing) -> Self {
        match smoothing {
            Smoothing::MovingAverage(count) => Self::MovingAverage(Samples::new(count)),
            Smoothing::Exponential(alpha) => Self::Exponential { alpha, last: None },
        }
    }

    fn push(&mut self, temp: f32, usage: f64) -> (f32, f64) {
        match self {
            Self::MovingAverage(samples) => samples.push(temp, usage),
            Self::Exponential { alpha, last } => {
                let next = match *last {
                    Some((prev_temp, prev_usage)) => (
                        prev_temp + *alpha as f32 * (temp - prev_temp),
                        prev_usage + *alpha * (usage - prev_usage),
                    ),
                    None => (temp, usage),
                };
                *last = Some(next);
                next
            }
        }
    }
}

pub struct Display {
    cpu: Cpu,
    pub mode: Mode,
    update: Duration,
    smoothing: Smoothing,
    fahrenheit: bool,
    alarm: bool,
    se_mode: bool,
}

impl Display {
    pub fn new(cpu: Cpu, mode: &Mode, update: Duration, smoothing: Smoothing, fahrenheit: bool, alarm: bool) -> Self {
        // Verify the display mode
        let mode = match mode {
            Mode::Default => DEFAULT_MODE,
            Mode::Auto => Mode::Auto,
            Mode::CpuTemperature => Mode::CpuTemperature,
            Mode::CpuUsage => Mode::CpuUsage,
            _ => mode.support_error(),
        };

        Display {
            cpu,
            mode,
            update,
            smoothing,
            fahrenheit,
            alarm,
            se_mode: false,
        }
    }

    pub fn run(&mut self, api: &HidApi, vid: u16, pid: u16) {
        // Connect to device
        let device = api.open(vid, pid).unwrap_or_else(|_| device_error());

        // Identify device type based on product name. E.g.:
        // AK400 -> AK400 DIGITAL
        // A400  -> AK400 DIGITAL SE
        let prod_name = device.get_product_string().unwrap().unwrap();
        if !prod_name.starts_with("AK") {
            self.se_mode = true;
        }

        // Display warning if a required module is missing
        self.cpu.warn_temp();

        // Data packet
        let mut data: [u8; 64] = [0; 64];
        data[0] = 16;

        // Init sequence
        {
            let mut init_data = data;
            init_data[1] = 170;
            self.write(&device, init_data);
        }

        // Keep filter state across mode changes.
        let mut filter = Filter::new(self.smoothing);
        // Display loop
        match self.mode {
            Mode::Auto => {
                let mut initial_update = self.update;
                let mut mode = Mode::CpuTemperature;
                loop {
                    // Initial update
                    self.write(&device, self.status_message(&data, &mode, initial_update, &mut filter));

                    // Update until timeout
                    let timeout = Instant::now() + AUTO_MODE_INTERVAL;
                    while Instant::now() + self.update < timeout {
                        self.write(&device, self.status_message(&data, &mode, self.update, &mut filter));
                    }

                    // Make the next initial update faster to fit the timeframe
                    initial_update = timeout - Instant::now();

                    // Switch to the next display mode
                    mode = match mode {
                        Mode::CpuTemperature => Mode::CpuUsage,
                        Mode::CpuUsage => Mode::CpuTemperature,
                        _ => DEFAULT_MODE,
                    }
                }
            }
            _ => loop {
                self.write(&device, self.status_message(&data, &self.mode, self.update, &mut filter));
            },
        }
    }

    /// Reads the CPU status information and returns the data packet.
    fn status_message(&self, initial_data: &[u8; 64], mode: &Mode, update: Duration, filter: &mut Filter) -> [u8; 64] {
        // Read CPU utilization
        let cpu_instant = self.cpu.read_instant();

        // Wait
        sleep(update);

        let usage = self.cpu.get_usage_percent(cpu_instant);
        let temp = self.cpu.get_temp_degrees(self.fahrenheit);
        let (filtered_temp, filtered_usage) = filter.push(temp, usage);
        self.encode_status(*initial_data, mode, filtered_temp, filtered_usage, temp)
    }

    fn encode_status(
        &self,
        mut data: [u8; 64],
        mode: &Mode,
        filtered_temp: f32,
        filtered_usage: f64,
        raw_temp: f32,
    ) -> [u8; 64] {
        let temp = filtered_temp.round() as u8;
        let usage = filtered_usage.round() as u8;
        // Main display
        match mode {
            Mode::CpuTemperature => {
                data[1] = if self.fahrenheit { 35 } else { 19 };
                data[3] = temp / 100;
                data[4] = temp % 100 / 10;
                data[5] = temp % 10;
            }
            Mode::CpuUsage => {
                data[1] = 76;
                data[3] = usage / 100;
                data[4] = usage % 100 / 10;
                data[5] = usage % 10;
            }
            _ => (),
        }
        // Preserve upstream bar rounding when smoothing is disabled.
        let bar_usage = if self.smoothing.enabled() {
            filtered_usage
        } else {
            f64::from(usage)
        };
        data[2] = ((bar_usage / 10.0).round() as u8).clamp(1, 10);
        // Don't delay the alarm by averaging its input.
        let alarm_temp = raw_temp.round() as u8;
        data[6] = (self.alarm && alarm_temp >= if self.fahrenheit { TEMP_LIMIT_F } else { TEMP_LIMIT_C }) as u8;

        data
    }

    fn write(&self, device: &HidDevice, mut data: [u8; 64]) {
        // On "DIGITAL SE" devices, the report ID is not sent, making a -1 offset necessary for all bytes.
        if self.se_mode {
            data.copy_within(1.., 0);
        }
        device.write(&data).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn averages_available_samples_then_evicts_oldest() {
        let mut samples = Samples::new(4);
        assert_eq!(samples.push(44.25, 10.0), (44.25, 10.0));
        assert_eq!(samples.push(44.75, 20.0), (44.5, 15.0));
        samples.push(45.25, 30.0);
        assert_eq!(samples.push(45.75, 40.0), (45.0, 25.0));
        assert_eq!(samples.push(46.25, 50.0), (45.5, 35.0));
    }

    #[test]
    fn one_sample_does_not_smooth() {
        let mut samples = Samples::new(1);
        samples.push(60.0, 90.0);
        assert_eq!(samples.push(44.25, 12.5), (44.25, 12.5));
    }

    #[test]
    fn exponential_filter_starts_at_first_reading_and_follows_step() {
        let mut filter = Filter::new(Smoothing::Exponential(0.2));
        assert_eq!(filter.push(40.0, 0.0), (40.0, 0.0));
        assert_eq!(filter.push(50.0, 100.0), (42.0, 20.0));
        let (temp, usage) = filter.push(50.0, 100.0);
        assert!((temp - 43.6).abs() < 0.001);
        assert!((usage - 36.0).abs() < 0.001);
    }

    #[test]
    fn rounds_filtered_temperature_and_keeps_usage_bar_and_raw_alarm() {
        let display = Display::new(
            Cpu::new(),
            &Mode::CpuTemperature,
            Duration::from_millis(100),
            Smoothing::Exponential(0.2),
            false,
            true,
        );
        let packet = display.encode_status([0; 64], &Mode::CpuTemperature, 44.5, 14.75, 90.0);
        assert_eq!(&packet[1..7], &[19, 1, 0, 4, 5, 1]);
        let packet = display.encode_status([0; 64], &Mode::CpuTemperature, 44.49, 95.0, 44.0);
        assert_eq!(&packet[1..7], &[19, 10, 0, 4, 4, 0]);
    }
}
