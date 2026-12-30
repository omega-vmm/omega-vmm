use super::*;
use serde_json::{Value, json};
use std::num::NonZeroU8;

#[test]
fn sizes() {
    assert_eq!("512M".parse::<Size>().unwrap(), Size(512 << 20));
    assert_eq!("2G".parse::<Size>().unwrap(), Size(2 << 30));
    assert_eq!("4096".parse::<Size>().unwrap(), Size(4096));
    assert!("12Q".parse::<Size>().is_err());
    assert!("99999999999G".parse::<Size>().is_err());
    assert_eq!(Size(512 << 20).to_string(), "512M");
    assert_eq!(Size(3 << 30).to_string(), "3G");
    assert_eq!(Size(1536).to_string(), "1536");
}

#[test]
fn json_round_trips() {
    let vm: Vm = serde_json::from_str(
        r#"{
            "kernel": "vmlinuz",
            "memory": "1G",
            "shared_memory": true,
            "pci": [
                {"type": "root_port", "id": "rp0", "device":
                    {"type": "switch", "id": "sw0", "ports": [
                        {"type": "vfio_user", "socket": "pf.sock", "vfs": ["vf0.sock"]},
                        null
                    ]}},
                {"type": "root_port", "id": "rp1"}
            ]
        }"#,
    )
    .unwrap();
    assert_eq!(
        (vm.memory, vm.cpus, vm.cmdline.as_str()),
        (Size(1 << 30), DEFAULT_CPUS, "console=ttyS0")
    );
    let text = serde_json::to_string(&vm).unwrap();
    assert!(text.contains(r#""memory":"1G""#));
    assert_eq!(serde_json::from_str::<Vm>(&text).unwrap(), vm);
}

#[test]
fn cpus() {
    let n = |n| NonZeroU8::new(n).unwrap();
    assert_eq!("4".parse::<Cpus>().unwrap(), Cpus::cores(n(4)));
    let smt = "sockets=2,cores=3,threads=2".parse::<Cpus>().unwrap();
    assert_eq!(
        (smt.sockets, smt.dies, smt.cores, smt.threads),
        (n(2), n(1), n(3), n(2))
    );
    assert_eq!(smt.count(), 12);
    assert_eq!(smt.to_string(), "sockets=2,cores=3,threads=2");
    assert_eq!(Cpus::cores(n(4)).to_string(), "4");
    assert_eq!(
        "threads=2".parse::<Cpus>().unwrap().to_string(),
        "cores=1,threads=2"
    );
    assert!("0".parse::<Cpus>().is_err());
    assert!("sockets=16,cores=16".parse::<Cpus>().is_err());
    assert!("sockets=2,cpus=4".parse::<Cpus>().is_err());
    let json = serde_json::to_string(&smt).unwrap();
    assert_eq!(serde_json::from_str::<Cpus>(&json).unwrap(), smt);
}

#[test]
fn cpu_lists() {
    let list = |s: &str| s.parse::<CpuList>().map(|c| c.0);
    assert_eq!(list("0-3:8").unwrap(), [0, 1, 2, 3, 8]);
    assert_eq!(list("5:1-2").unwrap(), [1, 2, 5]);
    assert!(list("").unwrap().is_empty());
    assert!(list("3-1").is_err());
    assert!(list("0-2:2").is_err());
    assert_eq!(CpuList(vec![0, 1, 2, 4, 6, 7]).to_string(), "0-2:4:6-7");
}

/// What is on a tap prints as it did before there were sockets.
#[test]
fn net_json() {
    let round_trip = |json: &str| {
        let device: Device = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&device).unwrap(), json);
        device.to_string()
    };
    let tap = r#"{"type":"net","tap":"t0","mac":"52:54:00:00:00:01","queues":2}"#;
    assert_eq!(round_trip(tap), "net on tap t0");
    let bare = r#"{"type":"net","tap":"t0"}"#;
    let bare: Device = serde_json::from_str(bare).unwrap();
    assert_eq!(
        serde_json::to_string(&bare).unwrap(),
        r#"{"type":"net","tap":"t0","mac":null,"queues":1}"#
    );
    let socket = r#"{"type":"net","socket":"/run/n.sock","mac":null,"queues":1}"#;
    assert_eq!(round_trip(socket), "net on socket /run/n.sock");

    let error = |json: &str| {
        let e = serde_json::from_str::<Device>(json).unwrap_err();
        e.to_string()
    };
    let either = "either a tap or a socket";
    assert!(error(r#"{"type":"net"}"#).contains(either));
    assert!(error(r#"{"type":"net","tap":"t","socket":"s"}"#).contains(either));
    assert!(error(r#"{"type":"net","socket":"s","queues":2}"#).contains("one queue pair"));
    assert!(error(r#"{"type":"net","tap":""}"#).contains("needs a name"));
    assert!(error(r#"{"type":"net","tap":"t","sock":"s"}"#).contains("unknown field"));
}

#[test]
fn json_rejects_unknown_fields() {
    let bad = |s: &str| serde_json::from_str::<Vm>(s).is_err();
    assert!(bad(r#"{"kernel": "k", "colour": "red"}"#));
    assert!(bad(
        r#"{"kernel": "k", "pci": [{"type": "vfio_user", "sock": "a"}]}"#
    ));
    assert!(bad(r#"{"kernel": "k", "pci": [{"type": "bridge"}]}"#));
}

#[test]
fn memory_hotplug() {
    let refused = |more: Value| {
        let mut vm = json!({"kernel": "bzImage", "memory": "1G", "memory_hotplug": {"max": "8G"}});
        for (key, value) in more.as_object().unwrap() {
            vm[key] = value.clone();
        }
        let vm: Vm = serde_json::from_value(vm).unwrap();
        vm.validate().map_err(|e| e.to_string())
    };
    assert_eq!(refused(json!({})), Ok(()));
    let flag = flags::memory_hotplug("max=2G,numa=1").unwrap();
    assert_eq!((flag.max, flag.numa), (Size(2 << 30), 1));
    assert!(flags::memory_hotplug("numa=1").is_err());
    let nodes = json!([{"cpus": "0", "memory": "512M"}, {"memory": "512M"}]);
    let node = json!({"max": "2G", "numa": 1});
    assert_eq!(
        refused(json!({"memory_hotplug": node, "numa": nodes})),
        Ok(())
    );
    let fs = json!([{"type": "root_port", "id": "rp0", "device":
        {"type": "fs", "socket": "a.sock", "tag": "t"}}]);
    for (more, why) in [
        (
            json!({"memory": "8G"}),
            "memory hot-plug up to 8G: the VM has 8G from the start",
        ),
        (
            json!({"memory": "1000M"}),
            "memory hot-plug up to 8G: it must be a multiple of 128M more than \
             the 1000M from the start",
        ),
        (
            json!({"memory_hotplug": node}),
            "memory hot-plug: no NUMA node 1",
        ),
        (
            json!({"iommu": "intel"}),
            "memory hot-plug takes --iommu virtio, not intel",
        ),
        (json!({"pci": fs}), NO_FS),
    ] {
        assert_eq!(refused(more), Err(why.to_owned()));
    }
}

#[test]
fn a_vms_parts_agree() {
    let refused = |vm: Value| {
        let vm: Vm = serde_json::from_value(vm).unwrap();
        vm.validate().err().map(|e| e.to_string())
    };
    let vm = json!({"kernel": "bzImage"});
    assert_eq!(refused(vm.clone()), None);
    let mut port = vm.clone();
    port["pci"] = json!([{"type": "root_port", "id": "rp0", "numa": 1}]);
    let why = "root port rp0: no NUMA node 1";
    assert_eq!(refused(port.clone()), Some(why.to_owned()));
    port["numa"] = json!([{"memory": "256M"}, {"memory": "256M"}]);
    assert_eq!(refused(port), None);
    let mut memory = vm;
    memory["memory"] = json!("2G");
    memory["numa"] = json!([{"memory": "1G"}]);
    let why = "the NUMA nodes have 1073741824 bytes of memory, the VM 2G";
    assert_eq!(refused(memory), Some(why.to_owned()));
}
