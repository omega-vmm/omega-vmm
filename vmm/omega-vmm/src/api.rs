//! The REST API on `--api-socket`: the VM's configuration, and its hot-plug
//! ports, each of which takes a device by PUT and gives it up by DELETE.
//!
//!   GET    /v1/vm                  the VM, as `vmm --config` takes it
//!   GET    /v1/ports               every port, in tree order
//!   GET    /v1/ports/{id}          one port
//!   GET    /v1/ports/{id}/device   what is in it
//!   PUT    /v1/ports/{id}/device   hot-plug a device, and anything below it
//!   DELETE /v1/ports/{id}/device   press the attention button; the port is
//!                                  `ejecting` until the guest powers it off
//!
//! Errors are `{"error": "<why>"}`.

use crate::config::{Device, Vm};
use crate::fabric::{Error, Fabric};
use anyhow::{Context, Result, anyhow, bail};
use log::{info, warn};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use tiny_http::{Header, Response, Server};

pub(crate) fn serve(path: &Path, fabric: Arc<Fabric>, vm: Vm) -> Result<()> {
    drop(std::fs::remove_file(path));
    let server = Server::http_unix(path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    info!("API on {}", path.display());
    let json = Header::from_bytes("Content-Type", "application/json").unwrap();
    thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let mut body = String::new();
            let (status, reply) = match request.as_reader().read_to_string(&mut body) {
                Ok(_) => handle(
                    &fabric,
                    &vm,
                    request.method().as_str(),
                    request.url(),
                    &body,
                ),
                Err(e) => error(400, e),
            };
            let response = Response::from_string(reply.to_string())
                .with_status_code(status)
                .with_header(json.clone());
            if let Err(e) = request.respond(response) {
                warn!("API: {e}");
            }
        }
    });
    Ok(())
}

fn error(status: u16, why: impl std::fmt::Display) -> (u16, Value) {
    (status, json!({ "error": why.to_string() }))
}

fn handle(fabric: &Fabric, vm: &Vm, method: &str, url: &str, body: &str) -> (u16, Value) {
    let path: Vec<&str> = url.trim_matches('/').split('/').collect();
    let reply = match (method, path.as_slice()) {
        ("GET", ["v1", "vm"]) => Ok((
            200,
            json(Vm {
                pci: fabric.config(),
                ..vm.clone()
            }),
        )),
        ("GET", ["v1", "ports"]) => Ok((200, json(fabric.ports()))),
        ("GET", ["v1", "ports", id]) => fabric.port(id).map(|p| (200, json(p))),
        ("GET", ["v1", "ports", id, "device"]) => fabric.device(id).map(|d| (200, json(d))),
        ("PUT", ["v1", "ports", id, "device"]) => serde_json::from_str::<Device>(body)
            .map_err(|e| Error::Invalid(e.into()))
            .and_then(|dev| fabric.plug(id, &dev))
            .map(|p| (201, json(p))),
        ("DELETE", ["v1", "ports", id, "device"]) => fabric.unplug(id).map(|p| (202, json(p))),
        (_, ["v1", "vm" | "ports"] | ["v1", "ports", _] | ["v1", "ports", _, "device"]) => {
            return error(405, format!("{method} {url} is not allowed"));
        }
        _ => return error(404, format!("no resource {url}")),
    };
    reply.unwrap_or_else(|e| {
        let status = match e {
            Error::NoPort(_) | Error::Empty(_) => 404,
            Error::Occupied(_) => 409,
            Error::Invalid(_) => 400,
        };
        error(status, e)
    })
}

fn json(value: impl Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

/// A request to the API at `socket`; a reply other than 2xx is an error.
pub fn request(socket: &Path, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    let mut stream = UnixStream::connect(socket).with_context(|| socket.display().to_string())?;
    let body = body.map(Value::to_string).unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.0\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    let (head, body) = reply.split_once("\r\n\r\n").context("malformed reply")?;
    let status: u16 = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("malformed reply")?;
    let value: Value = serde_json::from_str(body).context("malformed reply")?;
    if !(200..300).contains(&status) {
        bail!("{}", value["error"].as_str().unwrap_or(body));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RootPort, Size, State};
    use crate::pci::{IoEvents, recording_irq};
    use std::num::NonZeroU8;
    use vm_memory::GuestAddress;

    fn setup() -> (Fabric, Vm) {
        let mem = vm_memory::GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let fabric = Fabric::new(recording_irq().0, mem, IoEvents::new(|_, _| {}));
        let rp = |id: &str| {
            Device::RootPort(RootPort {
                id: id.into(),
                device: None,
            })
        };
        let pci = vec![rp("rp0"), rp("rp1")];
        fabric.boot(&pci).unwrap();
        let vm = Vm {
            kernel: "bzImage".into(),
            initramfs: Vec::new(),
            cmdline: "console=hvc0".into(),
            memory: Size(1 << 30),
            cpus: NonZeroU8::new(2).unwrap(),
            pci: Vec::new(),
        };
        (fabric, vm)
    }

    #[test]
    fn vm_and_ports() {
        let (fabric, vm) = setup();
        let (status, body) = handle(&fabric, &vm, "GET", "/v1/vm", "");
        assert_eq!(status, 200);
        assert_eq!(body["memory"], "1G");
        assert_eq!(
            body["pci"][1],
            json!({"type": "root_port", "id": "rp1", "device": null})
        );

        let (status, body) = handle(&fabric, &vm, "GET", "/v1/ports", "");
        assert_eq!(status, 200);
        assert_eq!(body.as_array().unwrap().len(), 2);
        let (_, rp1) = handle(&fabric, &vm, "GET", "/v1/ports/rp1", "");
        assert_eq!(
            rp1,
            json!({"id": "rp1", "address": "0000:00:02.0", "slot": 2, "buses": [17, 32],
                   "state": "empty", "device": null})
        );
        assert_eq!(fabric.port("rp0").unwrap().state, State::Empty);
    }

    #[test]
    fn errors_say_why() {
        let (fabric, vm) = setup();
        let status = |method, url, body| handle(&fabric, &vm, method, url, body).0;
        assert_eq!(status("GET", "/v1/ports/rp9", ""), 404);
        assert_eq!(status("GET", "/v1/ports/rp0/device", ""), 404);
        assert_eq!(status("DELETE", "/v1/ports/rp0/device", ""), 404);
        assert_eq!(status("PUT", "/v1/ports/rp0/device", "{"), 400);
        let missing = r#"{"type": "vfio_user", "socket": "/nonexistent.sock"}"#;
        let (code, body) = handle(&fabric, &vm, "PUT", "/v1/ports/rp0/device", missing);
        assert_eq!(code, 400);
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("/nonexistent.sock")
        );
        let rp = r#"{"type": "root_port", "id": "rp2"}"#;
        assert_eq!(status("PUT", "/v1/ports/rp0/device", rp), 400);
        assert_eq!(status("PUT", "/v1/ports/rp9/device", rp), 404);
        assert_eq!(status("DELETE", "/v1/ports/rp0", ""), 405);
        assert_eq!(status("POST", "/v1/vm", ""), 405);
        assert_eq!(status("GET", "/v2/vm", ""), 404);
    }

    #[test]
    fn requests_over_the_socket() {
        let (fabric, vm) = setup();
        let dir = std::env::temp_dir().join(format!("vmm-api-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("api.sock");
        serve(&socket, Arc::new(fabric), vm).unwrap();
        let ports = request(&socket, "GET", "/v1/ports", None).unwrap();
        assert_eq!(ports[0]["id"], "rp0");
        let dev = json!({"type": "switch", "id": "sw0", "ports": []});
        let err = request(&socket, "PUT", "/v1/ports/rp0/device", Some(&dev)).unwrap_err();
        assert_eq!(err.to_string(), "switch sw0 needs 1 to 32 ports");
        drop(std::fs::remove_dir_all(&dir));
    }
}
