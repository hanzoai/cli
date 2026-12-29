use hanzo_client::zoo_types::{ChainOut, CreditWindowStatus};

pub(super) fn render(out: &mut String, chain: &ChainOut) {
    let state = match (
        chain.status.as_str(),
        chain.cached,
        chain.poai_anchors_status,
    ) {
        ("live", false, CreditWindowStatus::Live) => "live",
        ("live", true, CreditWindowStatus::Cached) => "cached",
        ("degraded", true, CreditWindowStatus::Stale) => {
            out.push_str(&format!(
                "  PoAI credits (stale, {}): current count unknown\n",
                chain.fetched_at
            ));
            return;
        }
        _ => {
            out.push_str("  PoAI credits: unavailable\n");
            return;
        }
    };
    out.push_str(&format!(
        "  PoAI credits ({state}, {}): {} observed\n",
        chain.fetched_at,
        chain.poai_anchors.len()
    ));
    for event in &chain.poai_anchors {
        out.push_str(&format!(
            "    block={} user_wei={} provider_wei={} tx={}\n",
            event.block, event.user_wei, event.provider_wei, event.tx
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_or_absent_windows_do_not_show_a_current_zero() {
        let mut chain = ChainOut {
            fetched_at: "1970-01-01T00:00:00Z".into(),
            ..ChainOut::default()
        };
        let mut text = String::new();
        render(&mut text, &chain);
        assert!(text.contains("unavailable") && !text.contains("0 observed"));

        chain.status = "degraded".into();
        chain.cached = true;
        chain.poai_anchors_status = CreditWindowStatus::Stale;
        text.clear();
        render(&mut text, &chain);
        assert!(text.contains("stale") && !text.contains("0 observed"));

        chain.status = "live".into();
        chain.poai_anchors_status = CreditWindowStatus::Cached;
        text.clear();
        render(&mut text, &chain);
        assert!(text.contains("cached") && text.contains("0 observed"));
    }
}
