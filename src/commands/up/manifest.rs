//! Workload manifests, static `hanzo.config.{json,ts}` discovery, and OCI
//! registry policy for `hanzo up`.

use anyhow::{bail, Context, Result};
use std::path::Path;

use super::budget;
use super::{
    Boot, CLOUD, CLOUD_EDGE_HTTP_PORT, CLOUD_HTTPS_NODE_PORT, CLOUD_HTTPS_PORT, CLOUD_NODE_PORT,
    CLOUD_OCI, CLOUD_PORT, DATA, LOCAL_CA_MOUNT, LOCAL_CA_SECRET,
};
use crate::image;

/// Declarative subset of `hanzo.config.json` / `hanzo.config.ts` read
/// statically without ever executing TypeScript.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppManifest {
    pub name: Option<String>,
    pub image: Option<String>,
    pub port: Option<u16>,
    pub cloud: Option<String>,
    pub staged: Option<String>,
    pub iam_issuer: Option<String>,
    pub ai_base_url: Option<String>,
    #[serde(default)]
    pub strict_registry: bool,
    /// How this directory becomes a Cloud image on this machine (`hanzo up --local`).
    pub local: Option<LocalBuild>,
}

/// A checkout's own build of Cloud: the command that makes it and where it leaves
/// the image. Read only when the person asks for `--local`; a `hanzo.config.ts`
/// cannot declare one, since nothing here runs TypeScript to find it.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalBuild {
    /// Run with `sh -c` in the directory that holds the config. Optional: a layout
    /// something else keeps current needs no command.
    pub build: Option<String>,
    /// The OCI image layout directory the build writes, relative to the config.
    pub image: String,
}

/// Returns true when `reference` targets a Hanzo-owned OCI registry.
pub fn is_hanzo_registry(reference: &str) -> bool {
    let Ok(parsed) = image::parse(reference) else {
        return false;
    };
    matches!(
        parsed.registry.to_ascii_lowercase().as_str(),
        "oci.hanzo.ai" | "pkg.hanzo.ai" | "forge.hanzo.ai" | "git.hanzo.ai"
    )
}

/// Choose the Cloud OCI image reference under Hanzo registry policy:
/// - In strict mode (`--strict-registry`), defaults to `CLOUD_OCI` and refuses
///   any non-Hanzo registry reference with zero silent GHCR fallback.
/// - Otherwise, when the caller left the default `CLOUD` and Hanzo OCI
///   credentials are available, upgrades to `CLOUD_OCI`.
pub fn select_cloud_image(
    requested: &str,
    strict_registry: bool,
    has_hanzo_oci_creds: bool,
) -> Result<String> {
    let chosen = if requested == CLOUD && (strict_registry || has_hanzo_oci_creds) {
        CLOUD_OCI.to_string()
    } else {
        requested.to_string()
    };
    if strict_registry && !is_hanzo_registry(&chosen) {
        bail!(
            "strict Hanzo registry mode refuses non-Hanzo image `{chosen}`; \
             use a digest or tag on `oci.hanzo.ai` (e.g. `{CLOUD_OCI}`)"
        );
    }
    Ok(chosen)
}

/// Select and resolve the Cloud image digest with safe fallback when the
/// opportunistic `CLOUD -> CLOUD_OCI` upgrade is unavailable.
///
/// In `--strict-registry` mode, zero fallback ever occurs. When the caller left
/// the default `CLOUD` reference and non-strict mode opportunistically upgraded
/// it to `CLOUD_OCI` because Hanzo OCI credentials were present, a failure
/// resolving `CLOUD_OCI` (e.g. `oci.hanzo.ai` returning 404 or unreachable)
/// warns and falls back to pinning `requested`.
pub(crate) async fn pin_cloud_image(
    http: &reqwest::Client,
    requested: &str,
    strict_registry: bool,
    has_hanzo_oci_creds: bool,
    architecture: &str,
    cfg: &mut crate::config::Config,
) -> Result<String> {
    let selected = select_cloud_image(requested, strict_registry, has_hanzo_oci_creds)?;
    match image::pin_with_config(http, &selected, architecture, cfg).await {
        Ok(pinned) => Ok(pinned),
        Err(err) if !strict_registry && selected != requested => {
            crate::warn(&format!(
                "could not resolve {selected} ({err:#}); falling back to {requested}"
            ));
            image::pin_with_config(http, requested, architecture, cfg).await
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
pub(crate) async fn pin_cloud_image_with<F, Fut>(
    requested: &str,
    strict_registry: bool,
    has_hanzo_oci_creds: bool,
    mut pin_fn: F,
) -> Result<String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let selected = select_cloud_image(requested, strict_registry, has_hanzo_oci_creds)?;
    match pin_fn(selected.clone()).await {
        Ok(pinned) => Ok(pinned),
        Err(err) if !strict_registry && selected != requested => {
            crate::warn(&format!(
                "could not resolve {selected} ({err:#}); falling back to {requested}"
            ));
            pin_fn(requested.to_string()).await
        }
        Err(err) => Err(err),
    }
}

/// Statically discover an optional `hanzo.config.json` or `hanzo.config.ts`
/// in `dir`. Never executes JavaScript or TypeScript.
pub fn discover_app_manifest(dir: &Path) -> Result<Option<AppManifest>> {
    let json_path = dir.join("hanzo.config.json");
    if json_path.is_file() {
        let raw = std::fs::read_to_string(&json_path)
            .with_context(|| format!("reading {}", json_path.display()))?;
        let parsed: AppManifest = serde_json::from_str(&raw)
            .with_context(|| format!("parsing {}", json_path.display()))?;
        return Ok(Some(parsed));
    }
    let ts_path = dir.join("hanzo.config.ts");
    if ts_path.is_file() {
        let raw = std::fs::read_to_string(&ts_path)
            .with_context(|| format!("reading {}", ts_path.display()))?;
        return Ok(Some(parse_static_ts_manifest(&raw)));
    }
    Ok(None)
}

/// Extract simple declarative string/bool/int fields from `hanzo.config.ts`
/// without executing arbitrary code.
pub(crate) fn parse_static_ts_manifest(src: &str) -> AppManifest {
    let extract_raw = |key: &str| -> Option<String> {
        for line in src.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") || trimmed.starts_with('*') {
                continue;
            }
            let Some(rest) = trimmed
                .strip_prefix(key)
                .or_else(|| trimmed.strip_prefix(&format!("\"{key}\"")))
                .or_else(|| trimmed.strip_prefix(&format!("'{key}'")))
            else {
                continue;
            };
            let rest = rest.trim_start();
            let Some(rest) = rest.strip_prefix(':') else {
                continue;
            };
            return Some(rest.trim().trim_end_matches(',').trim().to_string());
        }
        None
    };
    let extract_str = |key: &str| -> Option<String> {
        let val = extract_raw(key)?;
        let inner = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))?;
        (!inner.is_empty()).then(|| inner.to_string())
    };
    let port = extract_raw("port").and_then(|v| v.parse::<u16>().ok());
    let strict_registry = src.lines().any(|line| {
        let t = line.trim();
        !t.starts_with("//")
            && (t.starts_with("strictRegistry:") || t.starts_with("\"strictRegistry\":"))
            && t.contains("true")
    });
    AppManifest {
        name: extract_str("name"),
        image: extract_str("image"),
        port,
        cloud: extract_str("cloud"),
        staged: extract_str("staged"),
        iam_issuer: extract_str("iamIssuer"),
        ai_base_url: extract_str("aiBaseUrl"),
        strict_registry,
        local: None,
    }
}

pub(crate) fn yaml_env_block(name: &str, value: &str) -> Result<String> {
    if value.chars().any(|c| c.is_control()) {
        bail!("{name} must not contain control characters");
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!(
        "            - name: {name}\n              value: \"{escaped}\"\n"
    ))
}

/// Images this machine built carry this registry name, which is no registry: the
/// name cannot be pulled, so an image under it is one that was loaded.
pub(crate) const LOCAL_REGISTRY: &str = "hanzo.local";

/// Whether a reference names an image this machine built.
pub(crate) fn is_local(reference: &str) -> bool {
    reference
        .strip_prefix(LOCAL_REGISTRY)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The account Cloud's pod runs as. Its own, so what it may ask the API server is
/// what is granted below and nothing an unrelated pod in the namespace inherits.
pub(crate) const ACCOUNT: &str = "cloud";

/// The volume Cloud's data is kept on.
pub(crate) const DATA_CLAIM: &str = "cloud-data";

/// Where a build line would run. Cloud reads it; nothing here populates it.
const BUILD_NAMESPACE: &str = "hanzo-build";

/// The cluster's ground: everything the workload stands on and none of the
/// workload. The namespace, the account the pod runs as, what that account may ask
/// the API server, and the volume its data outlives a pod on.
///
/// **The grants are the requests Cloud makes, verb for verb.** Each was read off a
/// refusal in the pod's log when it ran as the namespace's default account:
///
/// - `pods` list and watch, cluster-wide: the KMS socket places a caller by the pod
///   it runs in, from a watch of the pods on this node (`NODE_NAME` narrows the
///   watch; RBAC cannot, so the grant is the cluster's).
/// - `jobs` list in its own namespace: the runner queue counts the runners in flight.
/// - `jobs` list in `hanzo-build`: the build line is read before a build is admitted.
/// - `apps.hanzo.ai` list in its own namespace: the deploy plane's health reads its
///   own resource kind. A local cluster has no such kind, and granted the read it
///   is told so (404) where it was told it may not ask.
///
/// Reading, in every case. A local runtime has no builders and no runners, so the
/// verbs that would start one are not granted, and asking for one is refused by
/// name rather than half done.
pub(crate) fn ground(data_mb: u64) -> String {
    format!(
        "apiVersion: v1
kind: Namespace
metadata:
  name: hanzo
---
apiVersion: v1
kind: Namespace
metadata:
  name: {BUILD_NAMESPACE}
---
apiVersion: v1
kind: ServiceAccount
metadata:
  name: {ACCOUNT}
  namespace: hanzo
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: hanzo-cloud
rules:
  - apiGroups: [\"\"]
    resources: [\"pods\"]
    verbs: [\"list\", \"watch\"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: hanzo-cloud
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: hanzo-cloud
subjects:
  - kind: ServiceAccount
    name: {ACCOUNT}
    namespace: hanzo
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {ACCOUNT}
  namespace: hanzo
rules:
  - apiGroups: [\"batch\"]
    resources: [\"jobs\"]
    verbs: [\"list\"]
  - apiGroups: [\"hanzo.ai\"]
    resources: [\"apps\"]
    verbs: [\"list\"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {ACCOUNT}
  namespace: hanzo
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {ACCOUNT}
subjects:
  - kind: ServiceAccount
    name: {ACCOUNT}
    namespace: hanzo
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {ACCOUNT}
  namespace: {BUILD_NAMESPACE}
rules:
  - apiGroups: [\"batch\"]
    resources: [\"jobs\"]
    verbs: [\"list\"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {ACCOUNT}
  namespace: {BUILD_NAMESPACE}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {ACCOUNT}
subjects:
  - kind: ServiceAccount
    name: {ACCOUNT}
    namespace: hanzo
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: {DATA_CLAIM}
  namespace: hanzo
spec:
  accessModes:
    - ReadWriteOnce
  resources:
    requests:
      storage: {data_mb}Mi
"
    )
}

/// The ground for a runtime of this shape. It is laid under every runtime, one
/// too small for Cloud included: a runtime started for something else still has a
/// namespace, and the size check belongs to the workload.
pub(crate) fn ground_for(boot: &Boot) -> String {
    ground(budget::data_mb(boot.disk_mb))
}

#[cfg(test)]
pub(crate) fn workload(image: &str) -> String {
    workload_for(&Boot {
        cpus: 4,
        memory_mb: 4096,
        disk_mb: 16384,
        cloud: image.to_string(),
        staged: None,
        iam_issuer: None,
        ai_base_url: None,
        strict_registry: false,
        local: None,
    })
    .expect("default workload renders")
}

/// Developer-shell environment variables forwarded into the local `cloud` pod
/// when set and non-empty (local OAuth dev credentials and AI provider keys).
pub(crate) const DEV_PASSTHROUGH_ENV: &[&str] = &[
    "HANZO_DEV_GITHUB_CLIENT_ID",
    "HANZO_DEV_GITHUB_CLIENT_SECRET",
    "HANZO_DEV_GOOGLE_CLIENT_ID",
    "HANZO_DEV_GOOGLE_CLIENT_SECRET",
    "GITHUB_APP_ID",
    "GITHUB_APP_CLIENT_ID",
    "GITHUB_APP_CLIENT_SECRET",
    "HANZO_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GROQ_API_KEY",
];

/// Local-dev OAuth credentials optionally hydrated from Cloud KMS under
/// `orgs/hanzo/local-dev/` when the developer is signed into `hanzo auth` and has not
/// explicitly set them in their shell.
pub(crate) const KMS_DEV_OAUTH_KEYS: &[&str] = &[
    "HANZO_DEV_GITHUB_CLIENT_ID",
    "HANZO_DEV_GITHUB_CLIENT_SECRET",
    "HANZO_DEV_GOOGLE_CLIENT_ID",
    "HANZO_DEV_GOOGLE_CLIENT_SECRET",
    "GITHUB_APP_ID",
];

/// Public (non-secret) localhost OAuth app identifiers configured for local dev.
/// Only emitted into the pod when the corresponding client secret is present.
pub(crate) const DEFAULT_DEV_GITHUB_APP_ID: &str = "6048323";
pub(crate) const DEFAULT_DEV_GITHUB_CLIENT_ID: &str = "Iv23liteMrQBMMKICoLj";
pub(crate) const DEFAULT_DEV_GOOGLE_CLIENT_ID: &str =
    "113591532635-i9hse6g1grc18bd327m2upbvki7qf3er.apps.googleusercontent.com";

fn extract_kms_secret_value(v: &serde_json::Value) -> Option<String> {
    let raw = v
        .get("value")
        .or_else(|| v.get("secret").and_then(|s| s.get("value")))
        .or_else(|| v.get("data").and_then(|d| d.get("value")))
        .and_then(|x| x.as_str())?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

async fn fetch_kms_dev_secret(
    http: &reqwest::Client,
    api_base: &str,
    bearer: &str,
    key: &str,
) -> Option<String> {
    let base = api_base.trim_end_matches('/');
    let urls = [
        format!("{base}/v1/kms/secrets/local-dev/{key}?env=dev"),
        format!("{base}/v1/kms/secrets/local-dev/{key}?env=prod"),
    ];
    for url in urls {
        let Ok(resp) = http
            .get(&url)
            .bearer_auth(bearer)
            .header("X-Org-Id", "hanzo")
            .send()
            .await
        else {
            return None;
        };
        if resp.status().is_success() {
            if let Ok(json) = resp.json::<serde_json::Value>().await {
                if let Some(val) = extract_kms_secret_value(&json) {
                    return Some(val);
                }
            }
            return None;
        }
        if resp.status() != reqwest::StatusCode::NOT_FOUND {
            return None;
        }
    }
    None
}

pub(crate) async fn fetch_dev_oauth_from_kms_at(
    http: &reqwest::Client,
    api_base: &str,
    bearer: &str,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for key in KMS_DEV_OAUTH_KEYS {
        if env_lookup(key)
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
        {
            continue;
        }
        if let Some(val) = fetch_kms_dev_secret(http, api_base, bearer, key).await {
            out.insert((*key).to_string(), val);
        }
    }
    out
}

/// Best-effort, fail-open hydration of local-dev OAuth credentials from Cloud
/// KMS (`orgs/hanzo/local-dev/`). Skips cleanly when unauthenticated, offline, in
/// hermetic tests, or when all keys are already provided in the shell.
pub(crate) async fn fetch_dev_oauth_from_kms(
    cfg: &mut crate::config::Config,
) -> std::collections::BTreeMap<String, String> {
    if crate::commands::lifecycle::client::hermetic_test_mode() {
        return std::collections::BTreeMap::new();
    }
    let any_missing = KMS_DEV_OAUTH_KEYS.iter().any(|k| {
        std::env::var(k)
            .ok()
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
    });
    if !any_missing {
        return std::collections::BTreeMap::new();
    }
    let Ok(Some((_id, tok))) =
        crate::iam::store::active_token(cfg, crate::iam::paths::DEFAULT_BRAND).await
    else {
        return std::collections::BTreeMap::new();
    };
    let active_api = crate::commands::network::active(cfg).api;
    let api_base = if active_api.contains("127.0.0.1")
        || active_api.contains("localhost")
        || active_api.contains("[::1]")
    {
        "https://api.hanzo.ai".to_string()
    } else {
        active_api
    };
    let Ok(http) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
    else {
        return std::collections::BTreeMap::new();
    };
    fetch_dev_oauth_from_kms_at(&http, &api_base, &tok.access_token, |k| {
        std::env::var(k).ok()
    })
    .await
}

pub(crate) fn workload_for_with_extra(
    boot: &Boot,
    extra: &std::collections::BTreeMap<String, String>,
) -> Result<String> {
    workload_for_with_env(boot, |k| {
        std::env::var(k)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| extra.get(k).cloned())
    })
}

pub(crate) fn has_dev_env_passthrough(env_lookup: impl Fn(&str) -> Option<String>) -> bool {
    let non_empty = |k: &str| {
        env_lookup(k)
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    };
    non_empty("AI_BASE_URL")
        || non_empty("CLOUD_AI_BASE_URL")
        || DEV_PASSTHROUGH_ENV.iter().any(|k| non_empty(k))
}

pub(crate) fn workload_for(boot: &Boot) -> Result<String> {
    workload_for_with_env(boot, |k| std::env::var(k).ok())
}

pub(crate) fn workload_for_with_env(
    boot: &Boot,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<String> {
    let image = &boot.cloud;
    let mut extra_env = String::new();
    extra_env.push_str(&yaml_env_block("IAM_DEV_BOOTSTRAP", "1")?);
    if let Some(v) = boot
        .staged
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        extra_env.push_str(&yaml_env_block("CLOUD_ENABLE_STAGED", v)?);
    }
    if let Some(v) = boot
        .iam_issuer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        extra_env.push_str(&yaml_env_block("CLOUD_IAM_ISSUER", v)?);
    } else {
        extra_env.push_str(&yaml_env_block("IAM_DEV_HOST_RELATIVE", "1")?);
    }
    let ai_base_url = boot
        .ai_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            env_lookup("CLOUD_AI_BASE_URL")
                .or_else(|| env_lookup("AI_BASE_URL"))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    if let Some(v) = ai_base_url.as_deref() {
        extra_env.push_str(&yaml_env_block("CLOUD_AI_BASE_URL", v)?);
    }
    let non_empty = |name: &str| {
        env_lookup(name)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let mut emitted = std::collections::BTreeSet::new();
    for name in DEV_PASSTHROUGH_ENV {
        if let Some(v) = non_empty(name) {
            extra_env.push_str(&yaml_env_block(name, &v)?);
            emitted.insert(*name);
        }
    }
    if (emitted.contains("HANZO_DEV_GITHUB_CLIENT_SECRET")
        || emitted.contains("GITHUB_APP_CLIENT_SECRET"))
        && !emitted.contains("HANZO_DEV_GITHUB_CLIENT_ID")
        && !emitted.contains("GITHUB_APP_CLIENT_ID")
    {
        extra_env.push_str(&yaml_env_block(
            "HANZO_DEV_GITHUB_CLIENT_ID",
            DEFAULT_DEV_GITHUB_CLIENT_ID,
        )?);
        emitted.insert("HANZO_DEV_GITHUB_CLIENT_ID");
    }
    if (emitted.contains("HANZO_DEV_GITHUB_CLIENT_SECRET")
        || emitted.contains("GITHUB_APP_CLIENT_SECRET"))
        && !emitted.contains("GITHUB_APP_ID")
    {
        extra_env.push_str(&yaml_env_block("GITHUB_APP_ID", DEFAULT_DEV_GITHUB_APP_ID)?);
    }
    if emitted.contains("HANZO_DEV_GOOGLE_CLIENT_SECRET")
        && !emitted.contains("HANZO_DEV_GOOGLE_CLIENT_ID")
    {
        extra_env.push_str(&yaml_env_block(
            "HANZO_DEV_GOOGLE_CLIENT_ID",
            DEFAULT_DEV_GOOGLE_CLIENT_ID,
        )?);
    }
    // The pod's share of the node, the bus's share of the disk: budget.rs.
    let budget = budget::plan(boot.memory_mb, boot.disk_mb)?;
    let cloud_memory_mi = budget.cloud_mb;
    let store_bytes = budget.store_bytes;
    // An image this machine built is in the node's store or it is nowhere: the
    // kubelet is told never to pull, so a missing one is `ErrImageNeverPull` and
    // not a registry's image under the same name. Decided by the name, which is
    // the fact about the image; how this invocation came by it is not.
    let pull_policy = if is_local(image) {
        "Never"
    } else {
        "IfNotPresent"
    };
    Ok(format!(
        "apiVersion: apps/v1
kind: Deployment
metadata:
  name: cloud
  namespace: hanzo
spec:
  replicas: 1
  strategy:
    type: Recreate
  selector:
    matchLabels:
      app: cloud
  template:
    metadata:
      labels:
        app: cloud
    spec:
      serviceAccountName: {ACCOUNT}
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        fsGroup: 65532
      containers:
        - name: cloud
          image: {image}
          imagePullPolicy: {pull_policy}
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities:
              drop:
                - ALL
          ports:
            - name: api
              containerPort: {CLOUD_PORT}
            - name: https
              containerPort: {CLOUD_HTTPS_PORT}
          env:
            - name: ZIP_RUNTIME_DIR
              value: /var/lib/cloud/run
            - name: CLOUD_KMS_MASTER_KEY_REF
              valueFrom:
                secretKeyRef:
                  name: cloud
                  key: master
            - name: CLOUD_MEMORY_REQUEST_MIB
              valueFrom:
                resourceFieldRef:
                  containerName: cloud
                  resource: requests.memory
                  divisor: 1Mi
            - name: NODE_NAME
              valueFrom:
                fieldRef:
                  fieldPath: spec.nodeName
            - name: CLOUD_PUBSUB_MAX_STORE
              value: \"{store_bytes}\"
            - name: CLOUD_INGRESS_EDGE_ENABLED
              value: \"true\"
            - name: CLOUD_INGRESS_HTTP_ADDR
              value: \":{CLOUD_EDGE_HTTP_PORT}\"
            - name: CLOUD_INGRESS_HTTPS_ADDR
              value: \":{CLOUD_HTTPS_PORT}\"
            - name: CLOUD_INGRESS_LOCAL_CA
              value: \"1\"
            - name: CLOUD_INGRESS_LOCAL_CA_CERT
              value: \"{LOCAL_CA_MOUNT}/ca.crt\"
            - name: CLOUD_INGRESS_LOCAL_CA_KEY
              value: \"{LOCAL_CA_MOUNT}/ca.key\"
{extra_env}          resources:
            requests:
              memory: {cloud_memory_mi}Mi
          readinessProbe:
            httpGet:
              path: /readyz
              port: {CLOUD_PORT}
            initialDelaySeconds: 1
            periodSeconds: 1
            failureThreshold: 300
          livenessProbe:
            httpGet:
              path: /healthz
              port: {CLOUD_PORT}
            periodSeconds: 10
            failureThreshold: 30
          volumeMounts:
            - name: data
              mountPath: /var/lib/cloud
            - name: tmp
              mountPath: /tmp
            - name: shm
              mountPath: /dev/shm
            - name: local-ca
              mountPath: {LOCAL_CA_MOUNT}
              readOnly: true
      volumes:
        - name: data
          persistentVolumeClaim:
            claimName: {DATA_CLAIM}
        - name: tmp
          emptyDir: {{}}
        - name: shm
          emptyDir:
            medium: Memory
            sizeLimit: 1Gi
        - name: local-ca
          secret:
            secretName: {LOCAL_CA_SECRET}
            optional: true
            defaultMode: 288
---
apiVersion: v1
kind: Service
metadata:
  name: cloud
  namespace: hanzo
spec:
  type: NodePort
  selector:
    app: cloud
  ports:
    - name: api
      port: {CLOUD_PORT}
      targetPort: {CLOUD_PORT}
      nodePort: {CLOUD_NODE_PORT}
    - name: https
      port: {CLOUD_HTTPS_PORT}
      targetPort: {CLOUD_HTTPS_PORT}
      nodePort: {CLOUD_HTTPS_NODE_PORT}
"
    ))
}

pub(crate) fn k3s_asset() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "k3s-arm64"
    } else {
        "k3s"
    }
}

pub(crate) fn k3s_airgap_asset() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "k3s-airgap-images-arm64.tar.zst"
    } else {
        "k3s-airgap-images-amd64.tar.zst"
    }
}

pub(crate) fn is_hanzo_artifact_url(url: &str) -> bool {
    let trimmed = url.trim();
    [
        "https://oci.hanzo.ai/",
        "https://pkg.hanzo.ai/",
        "https://hanzo.sh/",
        "https://get.hanzo.ai/",
        "https://releases.hanzo.ai/",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
}

pub(crate) fn install_cmd_for(
    strict_registry: bool,
    k3s_url_override: Option<&str>,
) -> Result<String> {
    if let Some(u) = k3s_url_override.map(str::trim).filter(|s| !s.is_empty()) {
        if strict_registry && !is_hanzo_artifact_url(u) {
            bail!(
                "refusing non-Hanzo k3s artifact URL '{u}' under --strict-registry; \
                 set HANZO_K3S_URL to a verified Hanzo-owned endpoint (pkg.hanzo.ai / oci.hanzo.ai)"
            );
        }
        return Ok(format!(
            "curl -fsSLo /usr/local/bin/k3s '{u}' && chmod +x /usr/local/bin/k3s"
        ));
    }
    if strict_registry {
        bail!(
            "refusing GitHub k3s download under --strict-registry; \
             set HANZO_K3S_URL to a verified Hanzo-owned k3s mirror (pkg.hanzo.ai / oci.hanzo.ai)"
        );
    }
    let bin_url = format!(
        "https://github.com/k3s-io/k3s/releases/latest/download/{}",
        k3s_asset()
    );
    let airgap = k3s_airgap_asset();
    let airgap_url = format!("https://github.com/k3s-io/k3s/releases/latest/download/{airgap}");
    Ok(format!(
        "curl -fsSLo /usr/local/bin/k3s '{bin_url}' && chmod +x /usr/local/bin/k3s && \
         mkdir -p {DATA}/agent/images && \
         curl -fsSLo {DATA}/agent/images/{airgap} '{airgap_url}'"
    ))
}

pub(crate) fn install_cmd(strict_registry: bool) -> Result<String> {
    let env_url = std::env::var("HANZO_K3S_URL").ok();
    install_cmd_for(strict_registry, env_url.as_deref())
}

pub(crate) fn has_workload_overrides(boot: &Boot) -> bool {
    boot.cloud != CLOUD
        || boot.strict_registry
        || boot.local.is_some()
        || boot.staged.is_some()
        || boot.iam_issuer.is_some()
        || boot.ai_base_url.is_some()
}
