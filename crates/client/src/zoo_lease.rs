//! The server is the lease authority. Validate the scoped lease it returns
//! before reporting a successful claim, renewal or release.
use super::{research::invalid, Error, LeaseOut, UpdateGenerationRequest};
use serde_json::Value;

pub(super) fn fence(req: &UpdateGenerationRequest) -> Result<(), Error> {
    let holder = req.holder.as_deref().is_some_and(|h| !h.trim().is_empty());
    if req.track.as_deref().is_some_and(|s| s.trim().is_empty())
        || ((req.track.is_some() || req.holder.is_some() || req.fencing_token.is_some())
            && (!holder || req.fencing_token.unwrap_or(0) == 0))
    {
        return Err(invalid(
            "a fenced generation update requires its holder and current fencing token",
        ));
    }
    Ok(())
}

pub(super) fn request(body: &Value, action: &str) -> Result<(), Error> {
    if body
        .get("track")
        .is_some_and(|v| v.as_str().unwrap_or_default().trim().is_empty())
    {
        return Err(invalid(
            "supply a non-empty track or omit it for the exclusive lease",
        ));
    }
    if action != "claim"
        && body["force"] != true
        && body["fencing_token"].as_u64().unwrap_or_default() == 0
    {
        return Err(invalid(
            "a current fencing token is required to renew or release a lease",
        ));
    }
    Ok(())
}

pub(super) fn reconcile(
    mut out: LeaseOut,
    family: &str,
    gen: &str,
    body: &Value,
    action: &str,
) -> Result<LeaseOut, Error> {
    let released = action == "release";
    let track = body["track"].as_str().unwrap_or_default().trim();
    let token = body["fencing_token"].as_u64();
    let problem = || {
        invalid("could not verify the returned lease. Read the private generation before retrying")
    };
    if out.visibility != "private_included" {
        return Err(problem());
    }
    if let Some(l) = &out.lease {
        if !l.family.eq_ignore_ascii_case(family)
            || !l.generation.eq_ignore_ascii_case(gen)
            || !l.track.eq_ignore_ascii_case(track)
            || l.fencing_token == 0
            || l.active == released
            || (out.fencing_token != 0 && out.fencing_token != l.fencing_token)
            || (out.released && !released)
            || token.is_some_and(|t| t != l.fencing_token)
            || (body["force"] != true && body["holder"].as_str().is_some_and(|h| h != l.holder))
            || body["job_id"].as_str().is_some_and(|j| j != l.job_id)
        {
            return Err(problem());
        }
        out.ok = true;
        out.released = released;
        out.fencing_token = l.fencing_token;
    } else if !(released
        && out.ok
        && out.released
        && out.fencing_token != 0
        && token == Some(out.fencing_token))
    {
        return Err(problem());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn require_scoped_proof_for_lease_transitions() {
        let mut req = UpdateGenerationRequest {
            track: Some("branch".into()),
            ..Default::default()
        };
        assert!(fence(&req).is_err());
        req.holder = Some("owner".into());
        req.fencing_token = Some(7);
        fence(&req).unwrap();
        let body = serde_json::to_value(req).unwrap();
        request(&body, "renew").unwrap();
        assert!(request(&json!({}), "release").is_err());
        let doc = json!({"visibility":"private_included","lease":{
            "family":"family","generation":"gen","fencing_token":7,"track":"branch","holder":"owner","active":false
        }});
        let read = |v: Value, action: &str| {
            reconcile(
                serde_json::from_value(v).unwrap(),
                "family",
                "gen",
                &body,
                action,
            )
        };
        let released = read(doc.clone(), "release").unwrap();
        assert!(released.ok && released.released && released.fencing_token == 7);
        assert!(read(doc.clone(), "renew").is_err());
        for (key, value) in [
            ("track", json!("")),
            ("holder", json!("other")),
            ("fencing_token", json!(8)),
            ("active", json!(true)),
        ] {
            let mut changed = doc.clone();
            changed["lease"][key] = value;
            assert!(read(changed, "release").is_err());
        }
    }
}
