use super::Gpu;
use anyhow::{ensure, Context, Result};
use serde_json::Value;

fn envelopes(value: &Value) -> impl Iterator<Item = &Value> {
    [Some(value), value.get("data")].into_iter().flatten()
}

pub(super) fn check_response(value: &Value) -> Result<()> {
    for layer in envelopes(value) {
        ensure!(
            layer.get("ok") != Some(&Value::Bool(false))
                && layer.get("error").is_none_or(Value::is_null)
                && layer.get("unavailable") != Some(&Value::Bool(true)),
            "GPU inventory is unavailable"
        );
    }
    Ok(())
}

pub(super) fn incomplete(value: &Value) -> bool {
    envelopes(value).any(|layer| match layer.get("degraded") {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Array(sources)) => !sources.is_empty(),
        _ => true,
    })
}

pub(super) fn device_filter(device: Option<&str>) -> Option<&str> {
    let id = device?.trim();
    let id = if id.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("gpu:")) {
        &id[4..]
    } else {
        id
    };
    (!id.is_empty()).then_some(id)
}
fn fill_device_id_from_device(val: &mut Value) {
    match val {
        Value::Object(map) => {
            let missing = map
                .get("device_id")
                .and_then(|v| v.as_str())
                .map(|s| s.is_empty())
                .unwrap_or(true);
            if missing {
                if let Some(dev) = map.get("device") {
                    let id = match dev {
                        Value::String(s) => Some(s.clone()),
                        Value::Object(o) => o.get("id").and_then(|v| v.as_str()).map(str::to_owned),
                        _ => None,
                    };
                    if let Some(id) = id {
                        map.insert("device_id".to_string(), Value::String(id));
                    }
                }
            }
            if let Some(Value::String(s)) = map.get("active_job").cloned() {
                if map.get("current_job").is_none() {
                    map.insert("current_job".to_string(), Value::String(s));
                }
                map.remove("active_job");
            }
        }
        Value::Array(items) => {
            for item in items {
                fill_device_id_from_device(item);
            }
        }
        _ => {}
    }
}

fn normalized_one(mut v: Value) -> Value {
    fill_device_id_from_device(&mut v);
    v
}

pub(crate) fn decode_gpus(value: &Value) -> Result<Vec<Gpu>> {
    check_response(value)?;
    let rows = envelopes(value)
        .find_map(|v| if v.is_array() { Some(v) } else { v.get("gpus") })
        .context("GPU inventory is missing its list")?;
    let gpus: Vec<Gpu> =
        serde_json::from_value(normalized_one(rows.clone())).context("decoding GPU inventory")?;
    ensure!(
        gpus.iter().all(|g| !g.id.trim().is_empty()),
        "GPU inventory contains an entry without an ID"
    );
    Ok(gpus)
}

pub(crate) fn decode_gpu(value: &Value) -> Result<Gpu> {
    check_response(value)?;
    let data = value.get("data").unwrap_or(value);
    let raw = value
        .get("gpu")
        .filter(|v| v.is_object())
        .or_else(|| data.get("gpu").filter(|v| v.is_object()))
        .unwrap_or(data);
    let gpu: Gpu =
        serde_json::from_value(normalized_one(raw.clone())).context("decoding GPU record")?;
    ensure!(!gpu.id.trim().is_empty(), "GPU record is missing its ID");
    Ok(gpu)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn distinguish_an_empty_inventory_from_an_unavailable_source() {
        for value in [json!([]), json!({"gpus":[]}), json!({"data":{"gpus":[]}})] {
            assert!(decode_gpus(&value).unwrap().is_empty());
            assert!(!incomplete(&value));
        }
        for value in [
            json!({}),
            json!({"gpus":[{}]}),
            json!({"ok":false,"gpus":[]}),
            json!({"data":{"error":"unavailable","gpus":[]}}),
            json!({"data":{"unavailable":true,"gpus":[]}}),
        ] {
            assert!(decode_gpus(&value).is_err());
            assert!(decode_gpu(&value).is_err());
        }
        let partial = json!({"data":{"gpus":[],"degraded":[{"source":"devices"}]}});
        assert!(incomplete(&partial));
        assert!(decode_gpus(&partial).unwrap().is_empty());
        assert!(!incomplete(&json!({"degraded":[]})));
    }

    #[test]
    fn normalize_devices_and_preserve_missing_utilization() {
        let gpu = json!({"id":"a:0","device":{"id":"a"},"active_job":"task"});
        let single = decode_gpu(&json!({"data":{"gpu":gpu}})).unwrap();
        let batch = decode_gpus(&json!([gpu])).unwrap();
        assert_eq!(batch, [single]);
        assert_eq!(batch[0].device_id, "a");
        assert_eq!(batch[0].current_job.as_deref(), Some("task"));
        assert!(batch[0].utilization_pct.is_none());
        assert_eq!(device_filter(Some(" GPU:a ")), Some("a"));
    }
}
