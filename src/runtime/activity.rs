//! Complete workflow index scans and validated mutations, shared by Science
//! and the CLI lifecycle verbs. Never commit results from a partial scan.
use super::{
    activity_pages as pages, workflow_activities_path, workflow_activity_cancel_path,
    workflow_activity_path, workflow_namespace, Seam,
};
use anyhow::{ensure, Context, Result};
use hanzo_client::Method;
use serde_json::{json, Value};

/// The visitor only accumulates local state. No writes inside a scan.
pub(crate) async fn scan_queue(
    seam: &Seam,
    namespace: &str,
    mut visit: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    let ns = workflow_namespace(namespace);
    let path = workflow_activities_path(ns);
    let mut scan = pages::ActivityPages::default();
    loop {
        let page = seam
            .send_json(
                Method::GET,
                &path,
                &scan.query()?,
                None,
                "list workflow activities",
            )
            .await
            .with_context(|| format!("incomplete activity scan in {ns}"))?;
        for row in scan.accept(page)? {
            pages::validate_scope(&row, ns)?;
            visit(row)?;
        }
        if !scan.has_more() {
            return Ok(());
        }
    }
}

pub(crate) async fn resolve_execution(
    seam: &Seam,
    namespace: &str,
    job: &str,
    run: Option<&str>,
) -> Result<pages::Execution> {
    let run = run.map(str::trim);
    ensure!(
        !job.trim().is_empty() && run != Some(""),
        "empty job or run ID"
    );
    let namespaces = pages::read_namespaces(namespace);
    if let ([physical], Some(run)) = (namespaces.as_slice(), run) {
        return Ok(pages::Execution {
            namespace: physical.to_string(),
            job: job.into(),
            run: run.into(),
        });
    }
    let mut found = None;
    for ns in namespaces {
        scan_queue(seam, ns, |row| {
            pages::Execution::select(&mut found, &row, ns, job, run)
        })
        .await?;
    }
    found
        .with_context(|| format!("no run, study, or job found for the requested execution {job:?}"))
}

pub(crate) async fn describe_activity(
    seam: &Seam,
    namespace: &str,
    job: &str,
    run: &str,
) -> Result<Value> {
    let ns = workflow_namespace(namespace);
    let path = workflow_activity_path(ns, job, run);
    let raw = seam
        .send_json(Method::GET, &path, &[], None, "describe workflow activity")
        .await?;
    pages::verify_execution(&raw, ns, job, run)?;
    pages::normalize(raw, ns)
}

pub(crate) async fn resolve_write(
    seam: &Seam,
    namespace: &str,
    job: &str,
    run: Option<&str>,
) -> Result<pages::Execution> {
    let selected = resolve_execution(seam, namespace, job, run).await?;
    ensure!(
        selected.namespace == workflow_namespace(namespace),
        "this job belongs to another queue. Pass --namespace {} explicitly",
        selected.namespace
    );
    Ok(selected)
}

pub(crate) async fn cancel_activity(
    seam: &Seam,
    namespace: &str,
    job: &str,
    run: Option<&str>,
    reason: &str,
) -> Result<Value> {
    let key = resolve_write(seam, namespace, job, run).await?;
    let path = workflow_activity_cancel_path(&key.namespace, &key.job, &key.run);
    let mut raw = seam
        .send_json(
            Method::POST,
            &path,
            &[],
            Some(json!({"reason":reason})),
            "cancel workflow activity",
        )
        .await
        .with_context(|| {
            format!(
                "cancellation unconfirmed for {job}/{}. Check status before retrying",
                key.run
            )
        })?;
    pages::verify_execution(&raw, &key.namespace, &key.job, &key.run)?;
    if raw.get("canceled") == Some(&Value::Bool(true)) && pages::status(&raw).is_empty() {
        raw["status"] = json!("canceled");
    }
    ensure!(
        pages::lifecycle(pages::status(&raw)).0 == "Canceled",
        "cancellation unconfirmed for {job}/{}. Check status before retrying",
        key.run
    );
    pages::normalize(raw, &key.namespace)
}

/// A request ID permits reconciliation. It does not prove acceptance.
pub(crate) async fn submit_activity(seam: &Seam, namespace: &str, body: Value) -> Result<Value> {
    let ns = workflow_namespace(namespace);
    let path = workflow_activities_path(ns);
    let (job, run) = pages::execution(&body)?;
    let (job, run) = (job.to_owned(), run.to_owned());
    let check = || {
        format!(
            "dispatch unconfirmed for {ns}/{job}/{run}. Reconcile this execution before retrying"
        )
    };
    let row = seam
        .send_json(
            Method::POST,
            &path,
            &[],
            Some(body),
            "dispatch workflow activity",
        )
        .await
        .with_context(check)?;
    pages::verify_execution(&row, ns, &job, &run).with_context(check)?;
    pages::normalize(row, ns).with_context(check)
}
