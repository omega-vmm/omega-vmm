//! PSCI, which starts and stops CPUs and the machine, and the SMC Calling
//! Convention's calls it is found by.

use machine::StopReason;
use machine::aarch64::mpidr;
use std::sync::{Condvar, Mutex};

const SMCCC_VERSION: u32 = 0x8000_0000;
const VERSION: u32 = 0x8400_0000;
const CPU_SUSPEND: u32 = 0x8400_0001;
const CPU_OFF: u32 = 0x8400_0002;
const CPU_ON: u32 = 0x8400_0003;
const AFFINITY_INFO: u32 = 0x8400_0004;
const MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
const SYSTEM_OFF: u32 = 0x8400_0008;
const SYSTEM_RESET: u32 = 0x8400_0009;
const FEATURES: u32 = 0x8400_000a;
/// In the number of a call that takes 64-bit arguments.
const SMC64: u32 = 1 << 30;

/// Version 1.1 of both.
const VERSION_1_1: i64 = 0x1_0001;
/// There is no Trusted OS to migrate.
const NO_TRUSTED_OS: i64 = 2;

const SUCCESS: i64 = 0;
const NOT_SUPPORTED: i64 = -1;
const INVALID_PARAMETERS: i64 = -2;
const ALREADY_ON: i64 = -4;
const ON_PENDING: i64 = -5;

/// Where a CPU starts, and what it has in X0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Start {
    pub entry: u64,
    pub context: u64,
}

#[derive(Clone, Copy, Debug)]
enum State {
    Off,
    /// Told to start, but yet to.
    Pending(Start),
    On,
}

/// What a call has the CPU that makes it do.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Return(i64),
    Off,
    Stop(StopReason),
}

/// Which CPUs are on.
#[derive(Debug)]
pub(super) struct Power {
    /// None once the VM stops.
    cpus: Mutex<Option<Vec<State>>>,
    changed: Condvar,
}

impl Power {
    /// With `count` CPUs, all off but the first, which is to `start`.
    pub(super) fn new(count: u8, start: Start) -> Self {
        let mut cpus = vec![State::Off; count.into()];
        cpus[0] = State::Pending(start);
        Self {
            cpus: Mutex::new(Some(cpus)),
            changed: Condvar::new(),
        }
    }

    /// Waits until CPU `n` is told to start, which it then has; None if the
    /// VM stops.
    pub(super) fn wait(&self, n: u8) -> Option<Start> {
        let mut cpus = self.cpus.lock().unwrap();
        loop {
            let state = &mut cpus.as_mut()?[usize::from(n)];
            if let State::Pending(start) = *state {
                *state = State::On;
                return Some(start);
            }
            cpus = self.changed.wait(cpus).unwrap();
        }
    }

    /// Starts CPU `n`, if it is off.
    fn on(&self, n: u8, start: Start) -> i64 {
        let mut cpus = self.cpus.lock().unwrap();
        let state = cpus.as_mut().and_then(|cpus| cpus.get_mut(usize::from(n)));
        let result = match state {
            None => INVALID_PARAMETERS,
            Some(State::On) => ALREADY_ON,
            Some(State::Pending(_)) => ON_PENDING,
            Some(state) => {
                *state = State::Pending(start);
                SUCCESS
            }
        };
        drop(cpus);
        self.changed.notify_all();
        result
    }

    /// Ends every wait.
    pub(super) fn stop(&self) {
        *self.cpus.lock().unwrap() = None;
        self.changed.notify_all();
    }

    /// Whether CPU `n` is off, as `AFFINITY_INFO` says it: on is 0, off is
    /// 1, and 2 is about to be on.
    fn info(&self, n: Option<u8>) -> i64 {
        let cpus = self.cpus.lock().unwrap();
        let state = n.and_then(|n| cpus.as_ref()?.get(usize::from(n)).copied());
        drop(cpus);
        match state {
            None => INVALID_PARAMETERS,
            Some(State::On) => 0,
            Some(State::Off) => 1,
            Some(State::Pending(_)) => 2,
        }
    }

    /// CPU `n` calls `args[0]`, with the rest its arguments.
    pub(super) fn call(&self, n: u8, args: [u64; 4]) -> Outcome {
        let function = args[0] as u32;
        let wide = function & SMC64 != 0;
        let arg = |i: usize| {
            if wide {
                args[i]
            } else {
                u64::from(args[i] as u32)
            }
        };
        Outcome::Return(match function & !SMC64 {
            CPU_ON => {
                let start = Start {
                    entry: arg(2),
                    context: arg(3),
                };
                cpu(arg(1)).map_or(INVALID_PARAMETERS, |n| self.on(n, start))
            }
            AFFINITY_INFO => self.info(cpu(arg(1))),
            // A CPU may wake at any time, so one that suspends does at once.
            CPU_SUSPEND => SUCCESS,
            _ if wide => NOT_SUPPORTED,
            VERSION | SMCCC_VERSION => VERSION_1_1,
            CPU_OFF => {
                if let Some(cpus) = &mut *self.cpus.lock().unwrap() {
                    cpus[usize::from(n)] = State::Off;
                }
                return Outcome::Off;
            }
            MIGRATE_INFO_TYPE => NO_TRUSTED_OS,
            SYSTEM_OFF => return Outcome::Stop(StopReason::Shutdown),
            SYSTEM_RESET => return Outcome::Stop(StopReason::Reset),
            FEATURES => features(arg(1) as u32),
            _ => NOT_SUPPORTED,
        })
    }
}

/// Whether there is a `function`.
const fn features(function: u32) -> i64 {
    match function {
        VERSION | CPU_OFF | MIGRATE_INFO_TYPE | SYSTEM_OFF | SYSTEM_RESET | FEATURES
        | SMCCC_VERSION => SUCCESS,
        _ => match function & !SMC64 {
            CPU_SUSPEND | CPU_ON | AFFINITY_INFO => SUCCESS,
            _ => NOT_SUPPORTED,
        },
    }
}

/// The CPU whose affinity is `target`.
fn cpu(target: u64) -> Option<u8> {
    (0..=u8::MAX).find(|n| mpidr(*n) == target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    const START: Start = Start {
        entry: 0x8020_0000,
        context: 7,
    };

    fn call(power: &Power, args: [u64; 4]) -> i64 {
        let outcome = power.call(0, args);
        let Outcome::Return(value) = outcome else {
            panic!("{outcome:?}");
        };
        value
    }

    #[test]
    fn a_cpu_goes_on_and_off() {
        let power = Power::new(18, START);
        let on = [(CPU_ON | SMC64).into(), 0x101, START.entry, START.context];
        let info = [(AFFINITY_INFO | SMC64).into(), 0x101, 0, 0];
        assert_eq!(call(&power, info), 1);
        assert_eq!(call(&power, on), SUCCESS);
        assert_eq!(call(&power, info), 2);
        assert_eq!(call(&power, on), ON_PENDING);
        assert_eq!(power.wait(17), Some(START));
        assert_eq!(call(&power, info), 0);
        assert_eq!(call(&power, on), ALREADY_ON);
        assert_eq!(power.call(17, [CPU_OFF.into(), 0, 0, 0]), Outcome::Off);
        assert_eq!(call(&power, info), 1);
        assert_eq!(call(&power, on), SUCCESS);
    }

    #[test]
    fn a_cpu_that_is_not_there() {
        let power = Power::new(2, START);
        for target in [2, 0x100, 0x1_0000, 1 << 32, !0] {
            let on = [(CPU_ON | SMC64).into(), target, 0, 0];
            assert_eq!(call(&power, on), INVALID_PARAMETERS, "{target:#x}");
        }
        // A 32-bit call has 32-bit arguments.
        assert_eq!(call(&power, [CPU_ON.into(), 1 << 32 | 1, 0, 0]), SUCCESS);
    }

    #[test]
    fn stopping_ends_a_wait() {
        let power = Arc::new(Power::new(1, START));
        assert_eq!(power.wait(0), Some(START));
        let waiter = Arc::clone(&power);
        let waiter = thread::spawn(move || waiter.wait(0));
        power.stop();
        assert_eq!(waiter.join().unwrap(), None);
        assert_eq!(power.wait(0), None);
    }

    #[test]
    fn what_there_is_and_is_not() {
        let power = Power::new(1, START);
        let features = |f: u32| call(&power, [FEATURES.into(), f.into(), 0, 0]);
        assert_eq!(call(&power, [VERSION.into(), 0, 0, 0]), VERSION_1_1);
        for f in [CPU_ON | SMC64, CPU_ON, SYSTEM_RESET, SMCCC_VERSION] {
            assert_eq!(features(f), SUCCESS, "{f:#x}");
        }
        // The TRNG, and SYSTEM_OFF as it is not called.
        for f in [0x8400_0050, SYSTEM_OFF | SMC64] {
            assert_eq!(features(f), NOT_SUPPORTED, "{f:#x}");
            assert_eq!(call(&power, [f.into(), 0, 0, 0]), NOT_SUPPORTED);
        }
        let stop = |f: u32| power.call(0, [f.into(), 0, 0, 0]);
        assert_eq!(stop(SYSTEM_OFF), Outcome::Stop(StopReason::Shutdown));
        assert_eq!(stop(SYSTEM_RESET), Outcome::Stop(StopReason::Reset));
    }
}
