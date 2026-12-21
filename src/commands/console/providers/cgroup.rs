//! Where a process lives, read from its cgroup. A process in a kubelet cgroup
//! belongs to a Pod whatever its name is, and is never a host process.
//!
//! cgroup v2 (`0::/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod<uid>.slice/cri-containerd-<id>.scope`)
//! and v1 / cgroupfs (`/kubepods/burstable/pod<uid>/<id>`) both name the Pod's uid
//! and the container's id; the cluster maps either to a Pod.

use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Host,
    Pod {
        /// `metadata.uid`, with the `_` that systemd cgroup names use turned back into `-`.
        uid: Option<String>,
        /// The runtime container id (64 hex), without its `containerd://` scheme.
        container: Option<String>,
    },
}

/// The place of process `pid`, read from `<root>/<pid>/cgroup` (`/proc` in
/// production). A process whose cgroup cannot be read, or any process on a host
/// without cgroups, is a host process.
pub fn place_of(root: &Path, pid: u32) -> Place {
    std::fs::read_to_string(root.join(pid.to_string()).join("cgroup"))
        .map(|text| parse(&text))
        .unwrap_or(Place::Host)
}

/// The place a `/proc/<pid>/cgroup` file names.
pub fn parse(text: &str) -> Place {
    for line in text.lines() {
        // `hierarchy:controllers:path`; v2 has one line, `0::path`.
        let Some(path) = line.splitn(3, ':').nth(2) else {
            continue;
        };
        let mut kubelet = false;
        let (mut uid, mut container) = (None, None);
        for part in path.split('/') {
            if part.starts_with("kubepods") {
                kubelet = true;
            }
            if let Some(u) = pod_uid(part) {
                kubelet = true;
                uid = Some(u);
            }
            if let Some((id, runtime)) = container_id(part, kubelet) {
                kubelet |= runtime;
                container = Some(id);
            }
        }
        if kubelet {
            return Place::Pod { uid, container };
        }
    }
    Place::Host
}

/// `kubepods-burstable-pod<uid>.slice`, `kubepods-pod<uid>.slice` or `pod<uid>`.
fn pod_uid(part: &str) -> Option<String> {
    let name = part.strip_suffix(".slice").unwrap_or(part);
    let uid = name
        .rsplit_once("-pod")
        .map(|(_, uid)| uid)
        .or_else(|| name.strip_prefix("pod"))?;
    let shaped = uid.len() == 36
        && uid
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '-' || c == '_');
    shaped.then(|| uid.replace('_', "-"))
}

/// A 64-hex container id, alone or as `cri-containerd-<id>.scope`. The second
/// answer is true when the name itself says a container runtime made it; a bare
/// id counts only below a kubelet cgroup, where `kubelet` is already true.
fn container_id(part: &str, kubelet: bool) -> Option<(String, bool)> {
    let name = part.strip_suffix(".scope").unwrap_or(part);
    let is_id = |s: &str| s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit());
    for prefix in ["cri-containerd-", "crio-"] {
        if let Some(id) = name.strip_prefix(prefix).filter(|s| is_id(s)) {
            return Some((id.to_string(), true));
        }
    }
    let id = name.strip_prefix("docker-").unwrap_or(name);
    (kubelet && is_id(id)).then(|| (id.to_string(), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    const UID: &str = "cc6e6e95-b47a-436e-b16c-0d0a4579ecb3";
    const ID: &str = "5b9761a946f6d757e1143b369c52975966e398e10fa69b7990a1cca290c0d9ec";

    fn pod(uid: Option<&str>, container: Option<&str>) -> Place {
        Place::Pod {
            uid: uid.map(str::to_string),
            container: container.map(str::to_string),
        }
    }

    #[test]
    fn a_containerd_scope_under_kubepods_is_a_pod() {
        let v2 = format!(
            "0::/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-podcc6e6e95_b47a_436e_b16c_0d0a4579ecb3.slice/cri-containerd-{ID}.scope\n"
        );
        assert_eq!(parse(&v2), pod(Some(UID), Some(ID)));
    }

    #[test]
    fn guaranteed_and_besteffort_pods_are_pods() {
        let guaranteed =
            "0::/kubepods.slice/kubepods-podcc6e6e95_b47a_436e_b16c_0d0a4579ecb3.slice\n";
        assert_eq!(parse(guaranteed), pod(Some(UID), None));
        let besteffort = format!(
            "0::/kubepods.slice/kubepods-besteffort.slice/kubepods-besteffort-podcc6e6e95_b47a_436e_b16c_0d0a4579ecb3.slice/crio-{ID}.scope\n"
        );
        assert_eq!(parse(&besteffort), pod(Some(UID), Some(ID)));
    }

    #[test]
    fn cgroupfs_and_v1_hierarchies_are_pods() {
        let v1 = format!(
            "12:memory:/kubepods/burstable/podcc6e6e95-b47a-436e-b16c-0d0a4579ecb3/{ID}\n1:name=systemd:/kubepods/burstable/podcc6e6e95-b47a-436e-b16c-0d0a4579ecb3/{ID}\n"
        );
        assert_eq!(parse(&v1), pod(Some(UID), Some(ID)));
    }

    #[test]
    fn a_runtime_scope_alone_is_a_pod_even_without_the_kubelet_slice() {
        let scope = format!("0::/system.slice/cri-containerd-{ID}.scope\n");
        assert_eq!(parse(&scope), pod(None, Some(ID)));
    }

    #[test]
    fn host_cgroups_are_not_pods() {
        for text in [
            "0::/system.slice/k3s.service\n",
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/hanzo.service\n",
            "0::/user.slice/user-1000.slice/session-3.scope\n",
            "0::/\n",
            "",
        ] {
            assert_eq!(parse(text), Place::Host, "{text:?}");
        }
        // A docker container on the host is not a k8s pod.
        let docker = format!("0::/system.slice/docker-{ID}.scope\n");
        assert_eq!(parse(&docker), Place::Host);
    }

    #[test]
    fn the_place_is_read_from_the_cgroup_file_of_the_pid() {
        let root = tempfile::tempdir().unwrap();
        for (pid, text) in [
            (
                10,
                format!("0::/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-podcc6e6e95_b47a_436e_b16c_0d0a4579ecb3.slice/cri-containerd-{ID}.scope\n"),
            ),
            (11, "0::/system.slice/k3s.service\n".to_string()),
        ] {
            let dir = root.path().join(pid.to_string());
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("cgroup"), text).unwrap();
        }
        assert_eq!(place_of(root.path(), 10), pod(Some(UID), Some(ID)));
        assert_eq!(place_of(root.path(), 11), Place::Host);
        assert_eq!(place_of(root.path(), 12), Place::Host, "gone: no file");
    }
}
