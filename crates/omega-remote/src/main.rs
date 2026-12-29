use anyhow::{Result, bail};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{Parser, Subcommand};
use omega_remote::request;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use vm_config::flags::Devices;
use vm_config::{PortError, State, Status};

/// Control a running omega-vmm through its REST API (omega-vmm --api-socket), which
/// `curl --unix-socket` reaches too.
#[derive(Parser, Debug)]
struct Args {
    #[arg(long, value_name = "PATH")]
    api_socket: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print the VM as JSON, which omega-vmm --config takes.
    Info,
    /// Press the power button, and wait for the guest to shut down.
    Shutdown {
        /// Return once the button is pressed.
        #[arg(long)]
        no_wait: bool,
        #[arg(long, value_name = "SECONDS", default_value_t = 60)]
        timeout: u64,
    },
    /// List the hot-plug ports.
    Ports,
    /// Hot-plug devices into PORT, the one without bus= in the slot:
    /// `plug rp1 --switch id=sw1,ports=2 --vfio-user socket=a.sock,bus=sw1.0`.
    /// Into an occupied PORT, in place of its device, as if swapped: its
    /// link is down until the guest powers the slot off and on, at once
    Plug {
        port: String,
        #[command(flatten)]
        devices: Devices,
    },
    /// Press PORT's attention button, and wait for the guest to power the
    /// slot off.
    Unplug {
        port: String,
        /// Return once the button is pressed.
        #[arg(long)]
        no_wait: bool,
        #[arg(long, value_name = "SECONDS", default_value_t = 30)]
        timeout: u64,
    },
    /// Have PORT detect ERROR, which it reports by Advanced Error
    /// Reporting as the guest has it configured.
    InjectError {
        port: String,
        #[arg(value_parser = PossibleValuesParser::new(PortError::ALL.map(PortError::name))
            .try_map(|name| name.parse::<PortError>()))]
        error: PortError,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args = Args::parse();
    let socket = &args.api_socket;
    match args.command {
        Command::Info => {
            let vm = request(socket, "GET", "/v1/vm", None)?;
            println!("{}", serde_json::to_string_pretty(&vm)?);
        }
        Command::Shutdown { no_wait, timeout } => {
            request(socket, "POST", "/v1/vm/power-button", None)?;
            if no_wait {
                return Ok(());
            }
            let deadline = Instant::now() + Duration::from_secs(timeout);
            // omega-vmm exits once the guest has shut down.
            while UnixStream::connect(socket).is_ok() {
                if Instant::now() > deadline {
                    bail!("the guest did not shut down in {timeout} s");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        Command::Ports => {
            let ports: Vec<Status> =
                serde_json::from_value(request(socket, "GET", "/v1/ports", None)?)?;
            print_ports(&ports);
        }
        Command::Plug { port, devices } => {
            let device = serde_json::to_value(devices.subtree()?)?;
            request(
                socket,
                "PUT",
                &format!("/v1/ports/{port}/device"),
                Some(&device),
            )?;
        }
        Command::Unplug {
            port,
            no_wait,
            timeout,
        } => {
            let path = format!("/v1/ports/{port}");
            request(socket, "DELETE", &format!("{path}/device"), None)?;
            if no_wait {
                return Ok(());
            }
            let deadline = Instant::now() + Duration::from_secs(timeout);
            loop {
                let status: Status = serde_json::from_value(request(socket, "GET", &path, None)?)?;
                if status.state == State::Empty {
                    break;
                }
                if Instant::now() > deadline {
                    bail!("the guest did not power {port} off in {timeout} s");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        Command::InjectError { port, error } => {
            let error = error.name().into();
            request(
                socket,
                "POST",
                &format!("/v1/ports/{port}/errors"),
                Some(&error),
            )?;
        }
    }
    Ok(())
}

fn print_ports(ports: &[Status]) {
    let header = ["PORT", "ADDRESS", "BUSES", "STATE", "DEVICE"].map(String::from);
    let rows: Vec<[String; 5]> = std::iter::once(header)
        .chain(ports.iter().map(|p| {
            [
                p.id.clone(),
                p.address.clone().unwrap_or_else(|| "-".into()),
                p.buses
                    .map_or_else(|| "-".into(), |[a, b]| format!("{a:02x}-{b:02x}")),
                p.state.to_string(),
                p.device.as_ref().map_or(String::new(), ToString::to_string),
            ]
        }))
        .collect();
    let w: [usize; 4] = std::array::from_fn(|i| rows.iter().map(|r| r[i].len()).max().unwrap());
    for [port, address, buses, state, device] in &rows {
        let line = format!(
            "{port:w0$}  {address:w1$}  {buses:w2$}  {state:w3$}  {device}",
            w0 = w[0],
            w1 = w[1],
            w2 = w[2],
            w3 = w[3]
        );
        println!("{}", line.trim_end());
    }
}
