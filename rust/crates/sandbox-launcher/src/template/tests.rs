use std::path::Path;

use serde_json::json;

use super::*;
use crate::config::OciRuntime;
use crate::fake::{DIGEST, test_config};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn body() -> Value {
    body_with(None)
}

fn body_with(oci_runtime: Option<OciRuntime>) -> Value {
    body_for(oci_runtime, &seccomp::Delivery::Inline)
}

fn body_for(oci_runtime: Option<OciRuntime>, delivery: &seccomp::Delivery) -> Value {
    let config = test_config(&std::fs::canonicalize(std::env::temp_dir()).unwrap());
    let config = Config {
        socket_host_dir: Path::new("/run/aks").into(),
        ..config
    };
    let ws = WorkspaceId::parse("ws-1").unwrap();
    let tier = Tier {
        cpus_milli: 1500,
        memory_bytes: 1 << 30,
        pids: 256,
    };
    let machine = Machine {
        ws: &ws,
        generation: 7,
        tier: &tier,
        image: config.image(DIGEST).expect("the configured image"),
        socket_dir: "/run/aks/m0123456789abcdef0123456",
        channel_token: TOKEN,
        seccomp: delivery,
        runtime: oci_runtime,
    };
    container_body(&config, machine)
}

/// The whole create body, field by field.
#[test]
fn create_body_snapshot() {
    let expected = json!({
        "Image": format!("localhost/agentkit-sandbox@{DIGEST}"),
        "Entrypoint": ["/usr/local/bin/agentkit-sandboxd"],
        "Cmd": [],
        "Env": [
            "AGENTKIT_GENERATION=7",
            format!("AGENTKIT_IMAGE_DIGEST={DIGEST}"),
            format!("AGENTKIT_CHANNEL_TOKEN={TOKEN}"),
            "AGENTKIT_CONTROL_SOCKET=/run/agentkit/control.sock",
            "AGENTKIT_EGRESS_SOCKET=/run/agentkit/egress.sock",
        ],
        "User": "1000:1000",
        "WorkingDir": "/workspace",
        "Labels": {
            "agentkit.sandbox.generation": "7",
            "agentkit.sandbox.image": DIGEST,
            "agentkit.sandbox.managed": "1",
            "agentkit.sandbox.workspace": "ws-1",
        },
        "HostConfig": {
            "NetworkMode": "none",
            "CapDrop": ["ALL"],
            "SecurityOpt": [
                "no-new-privileges",
                format!("seccomp={}", crate::seccomp::PROFILE),
            ],
            "Privileged": false,
            "ReadonlyRootfs": true,
            "Tmpfs": {
                "/tmp": "rw,nosuid,nodev,noexec,size=268435456",
                "/var/tmp": "rw,nosuid,nodev,noexec,size=67108864",
            },
            "PidsLimit": 256,
            "OomScoreAdj": 1000,
            "IpcMode": "private",
            "CgroupnsMode": "private",
            "LogConfig": { "Type": "json-file", "Config": { "max-size": "10m", "max-file": "2" } },
            "Ulimits": [
                { "Name": "core", "Soft": 0, "Hard": 0 },
                { "Name": "nofile", "Soft": 4096, "Hard": 4096 },
                { "Name": "nproc", "Soft": 512, "Hard": 512 },
                { "Name": "fsize", "Soft": 10737418240u64, "Hard": 10737418240u64 },
            ],
            "Memory": 1_073_741_824u64,
            "MemorySwap": 1_073_741_824u64,
            "NanoCpus": 1_500_000_000u64,
            "Init": false,
            "AutoRemove": false,
            "RestartPolicy": { "Name": "no" },
            "Mounts": [
                { "Type": "volume", "Source": "aks-ws-ws-1", "Target": "/workspace" },
                { "Type": "volume", "Source": "aks-home-ws-1", "Target": "/home/agent" },
                {
                    "Type": "bind",
                    "Source": "/run/aks/m0123456789abcdef0123456",
                    "Target": "/run/agentkit",
                    "ReadOnly": true,
                },
            ],
        },
    });
    assert_eq!(body(), expected);
}

/// The properties the threat model rests on, checked one by one so a
/// snapshot update cannot drop one silently.
#[test]
fn create_body_keeps_the_security_properties() {
    let body = body();
    let host = &body["HostConfig"];
    assert_eq!(host["NetworkMode"], "none");
    assert_eq!(host["CapDrop"], json!(["ALL"]));
    assert_eq!(host["ReadonlyRootfs"], true);
    assert_eq!(host["Privileged"], false);
    assert_eq!(host["OomScoreAdj"], 1000);
    assert_eq!(host["IpcMode"], "private");
    assert_eq!(host["CgroupnsMode"], "private");
    assert_eq!(host["LogConfig"]["Config"]["max-size"], "10m");
    assert_eq!(host["LogConfig"]["Config"]["max-file"], "2");
    assert_eq!(host["Ulimits"][0]["Name"], "core");
    assert_eq!(host["Ulimits"][0]["Hard"], 0);
    let options: Vec<&str> = host["SecurityOpt"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| option.as_str().unwrap())
        .collect();
    assert!(options.contains(&"no-new-privileges"));
    let seccomp: Vec<&str> = options
        .iter()
        .filter_map(|option| option.strip_prefix("seccomp="))
        .collect();
    assert_eq!(seccomp.len(), 1, "exactly one seccomp option");
    let profile: Value = serde_json::from_str(seccomp[0]).unwrap();
    assert_eq!(profile["defaultAction"], "SCMP_ACT_ERRNO");
    assert!(!seccomp[0].contains("unconfined"));
    assert_eq!(host["Init"], false);
    assert_eq!(host["AutoRemove"], false);
    assert!(host["PidsLimit"].as_u64().unwrap() > 0);
    assert_eq!(host["MemorySwap"], host["Memory"]);
    assert!(host["Memory"].as_u64().unwrap() > 0);
    assert!(host["NanoCpus"].as_u64().unwrap() > 0);
    for tmpfs in ["/tmp", "/var/tmp"] {
        let options = host["Tmpfs"][tmpfs].as_str().unwrap();
        assert!(options.contains("noexec") && options.contains("size="));
    }
    let mounts = host["Mounts"].as_array().unwrap();
    let bind = mounts.iter().find(|m| m["Type"] == "bind").unwrap();
    assert_eq!(bind["ReadOnly"], true);
    assert_eq!(bind["Target"], "/run/agentkit");
    let text = body.to_string();
    for absent in [
        "NoCopy",
        "VolumeOptions",
        "Binds",
        "Devices",
        "CapAdd",
        "PortBindings",
        "NetworkingConfig",
        "Volumes",
    ] {
        assert!(!text.contains(absent), "{absent} in {text}");
    }
}

/// An unset OCI runtime sends no `Runtime`, so the container runtime's own
/// default applies as before.
#[test]
fn unset_oci_runtime_omits_the_field() {
    let body = body();
    assert!(body["HostConfig"].get("Runtime").is_none());
}

#[test]
fn configured_oci_runtime_is_sent_by_name() {
    for (runtime, name) in [
        (OciRuntime::Runc, "runc"),
        (OciRuntime::Crun, "crun"),
        (OciRuntime::Runsc, "runsc"),
    ] {
        let body = body_with(Some(runtime));
        assert_eq!(body["HostConfig"]["Runtime"], name);
        // Everything else is the default template.
        let mut without = body.clone();
        without["HostConfig"]
            .as_object_mut()
            .unwrap()
            .remove("Runtime");
        assert_eq!(without, self::body());
    }
}

/// Podman gets the profile as a file path: the same body with only the
/// seccomp option changed, and no inline JSON anywhere.
#[test]
fn podman_delivery_sends_the_profile_path() {
    let path = "/var/lib/aks-launcher/seccomp-profile.json";
    let body = body_for(None, &seccomp::Delivery::File(path.into()));
    let options = &body["HostConfig"]["SecurityOpt"];
    assert_eq!(
        options,
        &json!(["no-new-privileges", format!("seccomp={path}")])
    );
    assert!(!body.to_string().contains("SCMP_ACT_ERRNO"));
    let mut inline = body.clone();
    inline["HostConfig"]["SecurityOpt"] = self::body()["HostConfig"]["SecurityOpt"].clone();
    assert_eq!(inline, self::body());
}

/// The configuration's `auto` never reaches the body: only the runtime
/// the launcher resolved does.
#[test]
fn the_configured_choice_is_not_sent_only_the_resolved_runtime() {
    use crate::config::OciRuntimeChoice;
    let config = Config {
        oci_runtime: Some(OciRuntimeChoice::Auto),
        ..test_config(&std::fs::canonicalize(std::env::temp_dir()).unwrap())
    };
    let ws = WorkspaceId::parse("ws-1").unwrap();
    let tier = Tier {
        cpus_milli: 1500,
        memory_bytes: 1 << 30,
        pids: 256,
    };
    let delivery = seccomp::Delivery::Inline;
    let machine = Machine {
        ws: &ws,
        generation: 7,
        tier: &tier,
        image: config.image(DIGEST).expect("the configured image"),
        socket_dir: "/run/aks/m0123456789abcdef0123456",
        channel_token: TOKEN,
        seccomp: &delivery,
        runtime: None,
    };
    let body = container_body(&config, machine);
    assert!(body["HostConfig"].get("Runtime").is_none());
}
