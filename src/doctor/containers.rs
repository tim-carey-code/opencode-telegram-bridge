//! Doctor checks for everyone's container (`contrib/podman`): it answers with its own password, it is locked down
//! the way `person.container.in` sets it up (looked up with `podman inspect`), and from inside it the owner's OpenCode
//! can't be reached. Nothing here changes a container: `podman exec` only runs a short connection test in it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::{Finding, fail, find_in_path, ok, warn};
use crate::config::{Config, CredentialSource, Guest};
use crate::opencode;

/// The OpenCode version the bridge was checked against (AGENTS.md, "OpenCode API"); the image records its own.
pub const CHECKED_OPENCODE: &str = "2.4.6";
const VERSION_LABEL: &str = "io.github.opencode-telegram.opencode-version";

pub async fn checks(cfg: &Config, env: &dyn CredentialSource) -> Vec<Finding> {
    let guests = &cfg.telegram.guests;
    if guests.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let podman = find_in_path(env, "podman");
    match &podman {
        None => out.push(fail(
            "podman",
            "not installed, and every admin's OpenCode runs in a Podman container",
            "install Podman and set each person up: contrib/podman/README.md",
        )),
        Some(p) => match run(p, &["info", "--format", "{{.Host.Security.Rootless}}"]).await {
            Ok(s) if s.trim() == "true" => out.push(ok("podman", "rootless")),
            Ok(_) => out.push(fail(
                "podman",
                "not rootless for this user, so a container's root would be this machine's root",
                "run the bridge and the containers as your own user, not root (contrib/podman/README.md)",
            )),
            Err(e) => out.push(warn("podman", e, "check `podman info` works for this user")),
        },
    }
    let owner_port = url::Url::parse(&cfg.opencode.url)
        .ok()
        .and_then(|u| u.port_or_known_default());
    for g in guests {
        out.push(answers(g).await);
        let Some(p) = &podman else { continue };
        match run(p, &["inspect", "--type", "container", &g.opencode.container]).await {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(Value::Array(list)) if !list.is_empty() => out.extend(inspect_findings(g, &list[0])),
                _ => out.push(warn(
                    "container settings",
                    format!("{}: podman inspect gave nothing readable", g.name),
                    "run `podman inspect` on it by hand",
                )),
            },
            Err(_) => {
                out.push(fail(
                    "container",
                    format!("{}: no container named {}", g.name, g.opencode.container),
                    format!(
                        "set it up with contrib/podman/new-person.sh, or start it: systemctl --user start {}",
                        g.opencode.container
                    ),
                ));
                continue;
            }
        }
        if let Some(port) = owner_port {
            out.push(reaches_owner(p, g, port).await);
        }
    }
    out
}

/// Their OpenCode answers, with their password, in their folder.
async fn answers(g: &Guest) -> Finding {
    if g.opencode.password.expose().is_empty() {
        return fail(
            "container OpenCode",
            format!("{}: no password found for their OpenCode", g.name),
            format!(
                "contrib/podman/new-person.sh saves it as credentials/opencode-password-{} next to the config",
                g.id
            ),
        );
    }
    let client = match opencode::Client::for_guest(&g.opencode) {
        Ok(c) => c,
        Err(e) => return fail("container OpenCode", e.to_string(), "this is a bug; please report it"),
    };
    let dir = g.project.1.to_string_lossy();
    match client.list_agents(&dir).await {
        Ok(_) => ok(
            "container OpenCode",
            format!("{}: answers at {}", g.name, g.opencode.url),
        ),
        Err(e) if e.is_unauthorized() => fail(
            "container OpenCode",
            format!("{}: their OpenCode refused the password", g.name),
            format!(
                "the bridge's credential opencode-password-{} must match the container's secret {}-password",
                g.id, g.opencode.container
            ),
        ),
        Err(e) => fail(
            "container OpenCode",
            format!("{}: {e}", g.name),
            format!(
                "systemctl --user restart {c}; see why with journalctl --user -u {c} -n 50",
                c = g.opencode.container
            ),
        ),
    }
}

/// Reads `podman inspect` output for one container against what `contrib/podman/person.container.in` sets up.
pub fn inspect_findings(g: &Guest, v: &Value) -> Vec<Finding> {
    let who = &g.name;
    let hc = &v["HostConfig"];
    let mut out = Vec::new();
    let mut bad = |what: String| {
        out.push(fail(
            "container lockdown",
            format!("{who}: {what}"),
            "recreate it from contrib/podman/person.container.in: contrib/podman/new-person.sh --update",
        ))
    };
    if v["State"]["Running"] != Value::Bool(true) {
        bad("not running".into());
    }
    let user = v["Config"]["User"].as_str().unwrap_or("");
    if user.is_empty() || user == "0" || user.starts_with("0:") || user.starts_with("root") {
        bad(format!("runs as root inside (user {user:?})"));
    }
    if hc["Privileged"] == Value::Bool(true) {
        bad("is privileged".into());
    }
    // A non-root user has no effective capabilities either way; the bounding set is what DropCapability=all empties.
    if hc["CapAdd"].as_array().is_some_and(|a| !a.is_empty())
        || v["EffectiveCaps"].as_array().is_some_and(|a| !a.is_empty())
        || v["BoundingCaps"].as_array().is_some_and(|a| !a.is_empty())
    {
        bad("has Linux capabilities (drop them all)".into());
    }
    if hc["ReadonlyRootfs"] != Value::Bool(true) {
        bad("its system files are writable".into());
    }
    let nnp = hc["SecurityOpt"].as_array().is_some_and(|a| {
        a.iter()
            .any(|o| o.as_str().is_some_and(|s| s.starts_with("no-new-privileges")))
    });
    if !nnp {
        bad("can gain privileges (no-new-privileges is off)".into());
    }
    let unconfined = hc["SecurityOpt"].as_array().is_some_and(|a| {
        a.iter().filter_map(Value::as_str).any(|o| {
            matches!(
                o,
                "seccomp=unconfined" | "apparmor=unconfined" | "label=disable" | "label:disable"
            )
        })
    });
    if unconfined {
        bad("has its seccomp, AppArmor or SELinux confinement turned off".into());
    }
    for (key, what) in [
        ("PidMode", "processes"),
        ("IpcMode", "shared memory"),
        ("UTSMode", "host name"),
    ] {
        if hc[key].as_str() == Some("host") {
            bad(format!("shares this machine's {what} ({key}=host)"));
        }
    }
    if hc["Devices"].as_array().is_some_and(|a| !a.is_empty()) {
        bad("has devices of this machine passed in".into());
    }
    let net = hc["NetworkMode"].as_str().unwrap_or("");
    if net == "host" || net.starts_with("container:") || net.starts_with("ns:") {
        bad(format!(
            "shares a network with this machine or another container ({net})"
        ));
    }
    // The port: only on 127.0.0.1, and the one the bridge uses.
    let want_port = url::Url::parse(&g.opencode.url)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .map(|p| p.to_string());
    let bindings: Vec<(String, String)> = hc["PortBindings"]
        .as_object()
        .map(|m| {
            m.values()
                .filter_map(Value::as_array)
                .flatten()
                .map(|b| {
                    (
                        b["HostIp"].as_str().unwrap_or("").to_string(),
                        b["HostPort"].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some((ip, port)) = bindings.iter().find(|(ip, _)| ip != "127.0.0.1" && ip != "::1") {
        bad(format!(
            "port {port} is published on {} (other machines can reach it)",
            if ip.is_empty() { "every address" } else { ip }
        ));
    }
    if want_port.is_some() && !bindings.iter().any(|(_, p)| Some(p) == want_port.as_ref()) {
        bad(format!(
            "doesn't publish the port in its opencode_url ({})",
            g.opencode.url
        ));
    }
    // Folders: only their own may be bind-mounted.
    let theirs: Vec<PathBuf> = std::iter::once(g.project.1.clone())
        .chain(g.external_dirs.iter().cloned())
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .collect();
    let mut has_project = false;
    for m in v["Mounts"].as_array().into_iter().flatten() {
        if m["Type"] != "bind" {
            continue;
        }
        let src = PathBuf::from(m["Source"].as_str().unwrap_or(""));
        let src = std::fs::canonicalize(&src).unwrap_or(src);
        if !theirs.iter().any(|t| src.starts_with(t)) {
            bad(format!("can see {}, which isn't one of their folders", src.display()));
        }
        if Path::new(m["Destination"].as_str().unwrap_or("")) == g.project.1 && src == theirs[0] {
            has_project = true;
        }
    }
    if !has_project {
        bad(format!(
            "doesn't have their project folder at {} (the bridge names that folder)",
            g.project.1.display()
        ));
    }
    if out.is_empty() {
        out.push(ok(
            "container lockdown",
            format!("{who}: unprivileged user, no capabilities, read-only system, port on 127.0.0.1 only, only their folders"),
        ));
    }
    // Limits only warn: on cgroups v1 Podman can't set them rootless.
    let unlimited: Vec<&str> = [("memory", "Memory"), ("processes", "PidsLimit"), ("CPUs", "NanoCpus")]
        .into_iter()
        .filter(|(_, k)| {
            hc[*k].as_i64().unwrap_or(0) <= 0 && !(*k == "NanoCpus" && hc["CpuQuota"].as_i64().unwrap_or(0) > 0)
        })
        .map(|(name, _)| name)
        .collect();
    if !unlimited.is_empty() {
        out.push(warn(
            "container limits",
            format!("{who}: no limit on {}", unlimited.join(", ")),
            "this system may use cgroups v1, where rootless limits don't apply (most current distributions use v2), or the service file lost its PodmanArgs line",
        ));
    }
    match v["Config"]["Labels"][VERSION_LABEL].as_str() {
        Some(CHECKED_OPENCODE) => {}
        Some(other) => out.push(warn(
            "container OpenCode version",
            format!("{who}: OpenCode {other}; this bridge was checked against {CHECKED_OPENCODE}"),
            "make sure this bridge supports it, or go back: contrib/podman/update.sh --opencode 2.4.6",
        )),
        None => out.push(warn(
            "container OpenCode version",
            format!("{who}: the image doesn't say which OpenCode it has"),
            "build it from contrib/podman/Containerfile",
        )),
    }
    out
}

/// From inside their container, tries the owner's OpenCode port at every address that could lead to this machine:
/// the default gateway (pasta can map it to the host's loopback), 169.254.1.2 and `host.containers.internal`. An
/// address that is the container's own is skipped: its own OpenCode listens there, maybe on the same port.
const PROBE: &str = r#"
const net = require("net"), dns = require("dns"), os = require("os"), fs = require("fs");
const port = +process.argv[1];
const own = new Set(["127.0.0.1", "::1"]);
for (const list of Object.values(os.networkInterfaces())) for (const a of list) own.add(a.address);
const names = ["169.254.1.2", "host.containers.internal"];
try {
  for (const line of fs.readFileSync("/proc/net/route", "utf8").split("\n").slice(1)) {
    const f = line.trim().split(/\s+/);
    if (f[1] === "00000000" && f[2] && f[2] !== "00000000") {
      const h = f[2].match(/../g).reverse().map((x) => parseInt(x, 16)).join(".");
      names.push(h);
    }
  }
} catch {}
const tryOne = (name) => new Promise((done) => {
  dns.lookup(name, (err, addr) => {
    if (err || own.has(addr)) return done(null);
    const s = net.connect({ host: addr, port, timeout: 3000 });
    const end = (hit) => { s.destroy(); done(hit ? name + " (" + addr + ")" : null); };
    s.on("connect", () => end(true)); s.on("error", () => end(false)); s.on("timeout", () => end(false));
  });
});
Promise.all(names.map(tryOne)).then((hits) => console.log(hits.filter(Boolean).join(", ")));
"#;

async fn reaches_owner(podman: &Path, g: &Guest, port: u16) -> Finding {
    let port = port.to_string();
    let args = ["exec", &g.opencode.container, "node", "-e", PROBE, &port];
    match run(podman, &args).await {
        Ok(hit) if hit.trim().is_empty() => ok(
            "container network",
            format!("{}: can't reach your OpenCode from inside", g.name),
        ),
        Ok(hit) => fail(
            "container network",
            format!(
                "{}: reaches your OpenCode's port from inside, as {}",
                g.name,
                hit.trim()
            ),
            "use Network=pasta:--no-map-gw in their service file (contrib/podman/person.container.in), then restart it",
        ),
        Err(e) => warn(
            "container network",
            format!("{}: couldn't test from inside ({e})", g.name),
            "the image needs node (contrib/podman/Containerfile has it)",
        ),
    }
}

/// Runs podman with an argument list (no shell) and returns its output, or a short reason.
async fn run(podman: &Path, args: &[&str]) -> Result<String, String> {
    let out = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::new(podman)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "podman took too long".to_string())?
    .map_err(|e| format!("couldn't run podman: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err
            .lines()
            .last()
            .unwrap_or("podman failed")
            .chars()
            .take(200)
            .collect());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BuildLevel, GuestOpenCode, Secret};
    use serde_json::json;

    fn sam() -> Guest {
        Guest {
            id: 7,
            name: "sam".into(),
            project: ("game".into(), "/srv/guests/sam/game".into()),
            opencode: GuestOpenCode {
                url: "http://127.0.0.1:4101".into(),
                password: Secret::new("pw"),
                container: "opencode-guest-sam".into(),
            },
            providers: vec![],
            model: None,
            build: BuildLevel::None,
            start_in_build: false,
            external_dirs: vec![],
        }
    }

    /// Trimmed from `podman inspect` of a container made from person.container.in (Podman 4.9).
    fn as_made() -> Value {
        json!({
            "State": {"Running": true},
            "Config": {"User": "10001", "Labels": {VERSION_LABEL: "2.4.6"}},
            "EffectiveCaps": null,
            "BoundingCaps": null,
            "HostConfig": {
                "CapAdd": [], "CapDrop": ["CAP_CHOWN", "CAP_SETUID"], "Privileged": false, "ReadonlyRootfs": true,
                "SecurityOpt": ["no-new-privileges"], "NetworkMode": "pasta",
                "PortBindings": {"4096/tcp": [{"HostIp": "127.0.0.1", "HostPort": "4101"}]},
                "Memory": 4294967296_i64, "PidsLimit": 1024, "NanoCpus": 2000000000_i64
            },
            "Mounts": [
                {"Type": "volume", "Source": "/home/u/.local/share/containers/storage/volumes/h/_data",
                 "Destination": "/home/agent"},
                {"Type": "bind", "Source": "/srv/guests/sam/game", "Destination": "/srv/guests/sam/game"}
            ]
        })
    }

    fn levels(f: &[Finding]) -> Vec<(super::super::Level, String)> {
        f.iter().map(|x| (x.level, x.detail.clone())).collect()
    }

    #[test]
    fn a_container_made_from_the_template_passes() {
        let f = inspect_findings(&sam(), &as_made());
        assert!(f.iter().all(|x| x.level == super::super::Level::Ok), "{:?}", levels(&f));
    }

    #[test]
    fn each_loosened_setting_is_a_failure() {
        type Change = Box<dyn Fn(&mut Value)>;
        let cases: Vec<(&str, Change)> = vec![
            ("runs as root", Box::new(|v| v["Config"]["User"] = json!(""))),
            ("privileged", Box::new(|v| v["HostConfig"]["Privileged"] = json!(true))),
            (
                "capabilities",
                Box::new(|v| v["HostConfig"]["CapAdd"] = json!(["CAP_NET_RAW"])),
            ),
            ("capabilities", Box::new(|v| v["EffectiveCaps"] = json!(["CAP_CHOWN"]))),
            (
                "writable",
                Box::new(|v| v["HostConfig"]["ReadonlyRootfs"] = json!(false)),
            ),
            (
                "gain privileges",
                Box::new(|v| v["HostConfig"]["SecurityOpt"] = json!([])),
            ),
            (
                "shares a network",
                Box::new(|v| v["HostConfig"]["NetworkMode"] = json!("host")),
            ),
            (
                "every address",
                Box::new(|v| v["HostConfig"]["PortBindings"]["4096/tcp"][0]["HostIp"] = json!("")),
            ),
            (
                "doesn't publish",
                Box::new(|v| v["HostConfig"]["PortBindings"]["4096/tcp"][0]["HostPort"] = json!("4999")),
            ),
            (
                "isn't one of their folders",
                Box::new(|v| {
                    v["Mounts"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"Type": "bind", "Source": "/home/owner/.ssh", "Destination": "/home/agent/.ssh"}))
                }),
            ),
            (
                "doesn't have their project folder",
                Box::new(|v| v["Mounts"][1]["Destination"] = json!("/work")),
            ),
            ("not running", Box::new(|v| v["State"]["Running"] = json!(false))),
            // Without DropCapability=all a non-root user still has an empty EffectiveCaps, but a full bounding set.
            (
                "capabilities",
                Box::new(|v| v["BoundingCaps"] = json!(["CAP_CHOWN", "CAP_SETUID"])),
            ),
            (
                "confinement",
                Box::new(|v| v["HostConfig"]["SecurityOpt"] = json!(["no-new-privileges", "seccomp=unconfined"])),
            ),
            ("processes", Box::new(|v| v["HostConfig"]["PidMode"] = json!("host"))),
            (
                "shared memory",
                Box::new(|v| v["HostConfig"]["IpcMode"] = json!("host")),
            ),
            (
                "devices",
                Box::new(|v| v["HostConfig"]["Devices"] = json!([{"PathOnHost": "/dev/kvm"}])),
            ),
            (
                "doesn't have their project folder",
                Box::new(|v| v["Mounts"][1]["Source"] = json!("/srv/guests/sam")),
            ),
        ];
        for (why, change) in cases {
            let mut v = as_made();
            change(&mut v);
            let f = inspect_findings(&sam(), &v);
            assert!(
                f.iter()
                    .any(|x| x.level == super::super::Level::Fail && x.detail.contains(why)),
                "{why}: {:?}",
                levels(&f)
            );
        }
    }

    #[test]
    fn missing_limits_and_another_opencode_only_warn() {
        let mut v = as_made();
        v["HostConfig"]["Memory"] = json!(0);
        v["Config"]["Labels"][VERSION_LABEL] = json!("2.5.0");
        let f = inspect_findings(&sam(), &v);
        assert!(
            !f.iter().any(|x| x.level == super::super::Level::Fail),
            "{:?}",
            levels(&f)
        );
        assert!(
            f.iter()
                .any(|x| x.name == "container limits" && x.detail.contains("memory"))
        );
        assert!(
            f.iter()
                .any(|x| x.name == "container OpenCode version" && x.detail.contains("2.5.0"))
        );
    }
}
