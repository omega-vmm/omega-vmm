//! The vCPUs' threads: each makes its vCPU, runs it, times its exits, and
//! ends once the VM is to stop.

use crate::Exits;
use crate::exit_durations::ExitDurations;
use crate::metrics::{Metrics, Running};
use crate::vcpu::{Exit, Vcpu};
use anyhow::Result;
use machine::{Bus, StopReason};
use seccomp::{Seccomp, Thread};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Runs a vCPU of each of `seeds` until one fails or something sends on
/// `exit`, and stops them all.
pub(super) fn run<C: Vcpu>(
    seeds: Vec<C::Seed>,
    bus: &Arc<Bus>,
    (tx, rx): &Exits,
    seccomp: Seccomp,
    metrics: Option<&Metrics>,
) -> Result<StopReason> {
    let mut exits = Vec::new();
    if let Some(metrics) = metrics {
        exits.resize_with(seeds.len(), || Arc::new(ExitDurations::new(bus)));
        metrics.set(Some(Running {
            labels: bus.labels().to_vec(),
            exits: exits.clone(),
        }));
    }
    let mut vcpus = Vcpus::<C> {
        control: Arc::default(),
        threads: Vec::new(),
    };
    for (n, seed) in seeds.into_iter().enumerate() {
        let (tx, bus, control) = (tx.clone(), Arc::clone(bus), Arc::clone(&vcpus.control));
        let exits = exits.get(n).map(Arc::clone);
        let (made, kicker) = mpsc::channel();
        let run = move || {
            let exit = run_vcpu::<C>(seed, &made, &bus, &control, seccomp, exits.as_deref());
            if let Some(exit) = exit.transpose() {
                drop(tx.send(exit));
            }
        };
        let thread = thread::Builder::new().name(format!("vcpu{n}")).spawn(run)?;
        // One at a time, as an interrupt controller may number them in the
        // order they are made. One that fails says why on `tx`.
        let kicker = kicker.recv().ok();
        let made = kicker.is_some();
        vcpus.threads.push((thread, kicker));
        if !made {
            break;
        }
    }
    if vcpus.threads.iter().all(|(_, kicker)| kicker.is_some()) {
        vcpus.control.go();
    }
    let exit = rx.recv()?;
    drop(vcpus);
    if let Some(metrics) = metrics {
        metrics.set(None);
    }
    foremost(exit, rx)
}

/// The exit to act on of `exit` and those `rx` has since, once the vCPUs
/// have stopped: others may have reset too, but a failure or the user goes
/// first.
fn foremost(mut exit: Result<StopReason>, rx: &Receiver<Result<StopReason>>) -> Result<StopReason> {
    while matches!(exit, Ok(StopReason::Reset))
        && let Ok(other) = rx.try_recv()
    {
        exit = other;
    }
    exit
}

/// What has the vCPUs' threads start and stop.
#[derive(Debug, Default)]
struct Control {
    /// Set once every vCPU is made, or `stop` is: until then none runs.
    ready: OnceLock<()>,
    stop: AtomicBool,
}

impl Control {
    fn go(&self) {
        self.ready.get_or_init(|| ());
    }
}

/// The vCPUs' threads, each with what kicks its vCPU once it has one;
/// stopped when dropped.
struct Vcpus<C: Vcpu> {
    control: Arc<Control>,
    threads: Vec<(JoinHandle<()>, Option<C::Kicker>)>,
}

impl<C: Vcpu> Drop for Vcpus<C> {
    fn drop(&mut self) {
        self.control.stop.store(true, Ordering::Relaxed);
        self.control.go();
        // All at once: one that waits for a device would keep the rest running.
        // Again and again, as a kick may be lost on a vCPU that is about to
        // enter the guest.
        loop {
            let mut running = false;
            for (thread, kicker) in &self.threads {
                if !thread.is_finished() {
                    running = true;
                    if let Some(kicker) = kicker {
                        C::kick(kicker, thread);
                    }
                }
            }
            if !running {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        for (thread, _) in self.threads.drain(..) {
            // A thread that panics aborts the VMM.
            drop(thread.join());
        }
    }
}

/// Makes a vCPU of `seed`, sends what kicks it and, once all are made, runs
/// it until it stops the VM; None if told to stop. Times each access it
/// exits for, given `exits`.
fn run_vcpu<C: Vcpu>(
    seed: C::Seed,
    made: &Sender<C::Kicker>,
    bus: &Bus,
    control: &Control,
    seccomp: Seccomp,
    exits: Option<&ExitDurations>,
) -> Result<Option<StopReason>> {
    let mut vcpu = C::new(seed)?;
    drop(made.send(vcpu.kicker()));
    control.ready.wait();
    seccomp.confine(Thread::Vcpu)?;
    while !control.stop.load(Ordering::Relaxed) {
        let mut exited = None;
        let ran = vcpu.run(bus, || exited = exits.map(|_| Instant::now()))?;
        match ran {
            Exit::Access(target, access) => {
                if let (Some(exits), Some(exited)) = (exits, exited) {
                    exits.record(target, access, exited.elapsed());
                }
            }
            Exit::Nothing => {}
            Exit::Stop(exit) => return Ok(Some(exit)),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit_durations::Access;
    use anyhow::{anyhow, bail};
    use machine::Target;
    use metrics::Text;
    use std::sync::Mutex;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Did {
        Make(usize),
        Run(usize),
        Kick(usize),
        Drop(usize),
    }

    /// What vCPU `n` does each time it runs, until it does the last for ever.
    #[derive(Clone, Copy)]
    enum Does {
        FailToBeMade,
        Fail,
        Stop(StopReason),
        /// Is in the guest until kicked, the first few of which are lost.
        Guest,
        /// Is in the guest until this other is kicked, or for `TOO_LONG`.
        Outlast(usize),
        /// Is in the guest for a while, and then reads where no device is.
        Read,
        /// Keeps the text of the metrics.
        Metrics,
    }

    #[derive(Default)]
    struct Log {
        did: Mutex<Vec<Did>>,
        metrics: Metrics,
        text: Mutex<String>,
    }

    impl Log {
        fn did(&self, what: Did) {
            self.did.lock().unwrap().push(what);
        }

        fn kicks(&self, n: usize) -> usize {
            let did = self.did.lock().unwrap();
            did.iter().filter(|did| **did == Did::Kick(n)).count()
        }
    }

    type Seed = (usize, &'static [Does], Arc<Log>);

    struct Fake(Seed);

    const LOST: usize = 3;
    const TOO_LONG: Duration = Duration::from_secs(10);
    const IN_GUEST: Duration = Duration::from_millis(500);

    impl Vcpu for Fake {
        type Seed = Seed;
        type Kicker = (usize, Arc<Log>);

        fn new((n, does, log): Seed) -> Result<Self> {
            // For the next to go ahead of it, if it could.
            thread::sleep(Duration::from_millis(5));
            if matches!(does[0], Does::FailToBeMade) {
                bail!("vCPU {n} cannot be made");
            }
            log.did(Did::Make(n));
            Ok(Self((n, does, log)))
        }

        fn kicker(&self) -> Self::Kicker {
            (self.0.0, Arc::clone(&self.0.2))
        }

        fn run(&mut self, _: &Bus, exited: impl FnOnce()) -> Result<Exit> {
            let (n, does, log) = &mut self.0;
            log.did(Did::Run(*n));
            let now = does[0];
            if does.len() > 1 {
                *does = &does[1..];
            }
            match now {
                Does::Guest => {
                    while log.kicks(*n) <= LOST {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                Does::Outlast(other) => {
                    let began = Instant::now();
                    while log.kicks(other) == 0 && began.elapsed() < TOO_LONG {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                Does::Read => thread::sleep(IN_GUEST),
                Does::FailToBeMade | Does::Fail | Does::Stop(_) | Does::Metrics => {}
            }
            exited();
            Ok(match now {
                Does::Read => Exit::Access(Target::NO_MEMORY, Access::Read),
                Does::Stop(exit) => Exit::Stop(exit),
                Does::Metrics => {
                    *log.text.lock().unwrap() = text_of(&log.metrics);
                    Exit::Nothing
                }
                Does::Guest | Does::Outlast(_) => Exit::Nothing,
                Does::FailToBeMade | Does::Fail => return Err(anyhow!("vCPU {n} failed")),
            })
        }

        fn kick((n, log): &Self::Kicker, _: &JoinHandle<()>) {
            log.did(Did::Kick(*n));
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.0.2.did(Did::Drop(self.0.0));
        }
    }

    fn text_of(metrics: &Metrics) -> String {
        let mut out = Text::default();
        metrics.write(&mut out);
        out.as_str().to_owned()
    }

    /// Runs a vCPU for each of `vcpus`.
    fn run_all(vcpus: &[&'static [Does]]) -> (Result<StopReason>, Arc<Log>) {
        let log = Arc::<Log>::default();
        let seeds = (vcpus.iter().enumerate())
            .map(|(n, does)| (n, *does, Arc::clone(&log)))
            .collect();
        let exit = run::<Fake>(
            seeds,
            &Arc::new(Bus::new(&[]).unwrap()),
            &mpsc::channel(),
            Seccomp::Off,
            Some(&log.metrics),
        );
        (exit, log)
    }

    #[test]
    fn none_runs_until_all_are_made_in_order() {
        let stop: &[_] = &[Does::Stop(StopReason::Shutdown)];
        let (exit, log) = run_all(&[stop; 5]);
        assert_eq!(exit.unwrap(), StopReason::Shutdown);
        let did = log.did.lock().unwrap();
        assert_eq!(did[..5], [0, 1, 2, 3, 4].map(Did::Make));
    }

    #[test]
    fn one_that_cannot_be_made_stops_the_rest() {
        let guest: &[_] = &[Does::Guest];
        let (exit, log) = run_all(&[guest, guest, &[Does::FailToBeMade], guest]);
        assert_eq!(exit.unwrap_err().to_string(), "vCPU 2 cannot be made");
        let did = log.did.lock().unwrap();
        assert_eq!(did[..2], [0, 1].map(Did::Make));
        assert!(!did.contains(&Did::Make(3)), "{did:?}");
        for n in 0..2 {
            assert!(did.contains(&Did::Drop(n)), "{did:?}");
            assert!(!did.contains(&Did::Run(n)), "{did:?}");
        }
    }

    #[test]
    fn a_vcpu_is_kicked_until_it_stops() {
        // By when the first stops, the other is in the guest.
        let (exit, log) = run_all(&[
            &[Does::Read, Does::Stop(StopReason::Shutdown)],
            &[Does::Guest],
        ]);
        assert_eq!(exit.unwrap(), StopReason::Shutdown);
        assert!(log.kicks(1) > LOST);
        let did = log.did.lock().unwrap();
        assert!(did.contains(&Did::Drop(1)), "{did:?}");
    }

    #[test]
    fn one_that_is_slow_to_stop_holds_up_no_other() {
        let began = Instant::now();
        // By when the last stops, the others are in the guest.
        let (exit, _) = run_all(&[
            &[Does::Outlast(1)],
            &[Does::Guest],
            &[Does::Read, Does::Stop(StopReason::Shutdown)],
        ]);
        assert_eq!(exit.unwrap(), StopReason::Shutdown);
        assert!(began.elapsed() < TOO_LONG);
    }

    #[test]
    fn a_failure_goes_before_a_reset() {
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(StopReason::Reset)).unwrap();
        tx.send(Err(anyhow!("failed"))).unwrap();
        tx.send(Ok(StopReason::Reset)).unwrap();
        assert!(foremost(Ok(StopReason::Reset), &rx).is_err());
        assert_eq!(
            foremost(Ok(StopReason::Stopped), &rx).unwrap(),
            StopReason::Stopped
        );
        let (exit, _) = run_all(&[&[Does::Fail]]);
        assert_eq!(exit.unwrap_err().to_string(), "vCPU 0 failed");
    }

    #[test]
    fn an_exit_is_timed_from_when_the_guest_exits() {
        let (_, log) = run_all(&[&[Does::Read, Does::Metrics, Does::Stop(StopReason::Shutdown)]]);
        let text = log.text.lock().unwrap().clone();
        let value = |of: &str| -> f64 {
            let line = text.lines().find(|line| line.contains(of)).unwrap();
            line.rsplit(' ').next().unwrap().parse().unwrap()
        };
        assert!((value("_count") - 1.0).abs() < f64::EPSILON, "{text}");
        assert!(value("_sum") < IN_GUEST.as_secs_f64(), "{text}");
        assert!(!text_of(&log.metrics).contains("vcpu"), "stopped");
    }
}
