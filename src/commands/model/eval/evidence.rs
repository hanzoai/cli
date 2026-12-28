//! Display measurements from a saved native suite. Only the gate's independent
//! inspect-suite result can make the displayed single-format result eligible.
use super::REQUIRED_GATES_TOTAL;
use serde_json::Value;

#[derive(Default, Debug)]
pub(super) struct Measurement {
    pub passed: u32,
    pub total: u32,
    pub neutrality: bool,
    pub all_passed: bool,
    pub prompts_per_mode: Option<u32>,
    pub off: Option<u32>,
    pub on: Option<u32>,
}

fn count(v: &Value) -> Option<u32> {
    u32::try_from(v.as_u64()?).ok()
}

pub(super) fn parse_gate_summary(bytes: &[u8], inspected: bool) -> Measurement {
    let mut result = Measurement::default();
    let Ok(report) = serde_json::from_slice::<Value>(bytes) else {
        return result;
    };
    if report["qualification_scope"] != "single_format"
        || !report["steps"].is_object()
        || report["public_release_allowed"] != false
        || !matches!(
            report["outcome"].as_str(),
            Some("PASS" | "FAILED" | "BLOCKED" | "PARTIAL")
        )
    {
        return result;
    }
    let verdict = &report["verdict"];
    let Some(gates) = verdict["gates"].as_object() else {
        return result;
    };
    // Progress uses only numbered measurements. Extra policy checks do not
    // inflate progress. Repeated IDs make a summary ambiguous.
    for number in 1..=REQUIRED_GATES_TOTAL {
        let prefix = format!("gate_{number}_");
        let mut entries = gates.iter().filter(|(k, _)| k.starts_with(&prefix));
        let Some((_, gate)) = entries.next() else {
            continue;
        };
        if entries.next().is_some() {
            return Measurement::default();
        }
        let Some(mut passed) = gate["passed"].as_bool() else {
            continue;
        };
        if gate["status"] == "SKIPPED_OPTIONAL"
            || (gate["required"] == false && gate["receipt"].is_null())
        {
            continue;
        }
        passed &= gate.get("status").is_none_or(|s| s == "PASS")
            && gate
                .get("errors")
                .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty));
        result.total += 1;
        if number == 2 {
            result.off = count(&gate["thinking_off_items"]);
            result.on = count(&gate["thinking_on_items"]);
            if result.off == result.on {
                result.prompts_per_mode = result.off;
            }
            // A missing count is not a measurement. The native inspector
            // checks the configured minimum on both measured item sets.
            passed &= gate["thinking_off_passed"] == true
                && gate["thinking_on_passed"] == true
                && result.off.is_some_and(|n| n > 0)
                && result.on.is_some_and(|n| n > 0);
            result.neutrality = passed;
        }
        if passed {
            result.passed += 1;
        }
    }
    result.all_passed = inspected
        && result.passed == REQUIRED_GATES_TOTAL
        && result.neutrality
        && report["release_passed"] == true
        && report["outcome"] == "PASS"
        && verdict["verdict"] == "PASS";
    result
}
