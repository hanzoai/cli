//! Curation — the ONE table naming every product the command tree does not
//! surface at its own bare name, and why.
//!
//! Two readers, one table:
//!
//!   * `genproduct` APPLIES it — a curated product's operations are dropped, or
//!     relocated under another command.
//!   * `driftgate` EXCUSES it — a served product with no command is drift unless
//!     this table says otherwise, and the gate then counts how many times it had
//!     to say otherwise, and RUNS every spelling an entry claims.
//!
//! POLICY ONLY, and the test of an entry is ONE question: would it still hold if
//! the route were served perfectly? Each one answers yes, because each states a
//! fact about what a COMMAND LINE is — never a fact about what the server does.
//! Whether a route exists is the document's answer, made upstream by `genspec`
//! against cloud's own API document and downstream by `driftgate` against the
//! running host. THE CURATION LAW in `genproduct::main` enforces the first half:
//! it refuses to generate while any entry names a product `spec/cloud.json` does
//! not carry.
//!
//! A REASON THAT CANNOT BE FALSIFIED IS NOT A REASON — this table's second law,
//! and the one that made the reasons DATA instead of comments. Half of it used to
//! justify itself with "a local command owns this name", and two of those local
//! commands had been deleted, so 21 served `/v1/cd` operations and 4
//! `/v1/agent` ones reached nobody while the list still called it a decision. Now
//! [`Instead::Claimed`] and [`Instead::Under`] name a spelling `driftgate` RUNS,
//! and an entry whose spelling stops resolving turns CI red. What is left over —
//! the surfaces nothing reaches — must say so in `why`, in words, where the count
//! makes it impossible to look away from.
//!
//! "A LOCAL COMMAND OWNS THIS NAME" IS NOT AN ENTRY AT ALL, and that is the third
//! law. It was three — `code`, `billing`, `engine` — and each admitted in its own
//! `why` that the routes are served and reached by nobody: 7 + 25 + 4 operations
//! curated out on the strength of a name clash. A clash is not a decision, it is
//! an ARRANGEMENT, and `commands::product::augment` now makes it one: the local
//! command ABSORBS the product of its own name, and inside it a local subcommand
//! owns its name the same way. One law at every level, no table. Only a fact that
//! survives the arrangement — a name a command line cannot spend at all — is an
//! entry here.
//!
//! It is compiled into the two GENERATOR binaries and never into `hanzo`: a
//! shipped CLI carries no policy about products it does not have.

// Each reader uses a different half — `genproduct` applies the placement and
// never reads a reason, `driftgate` reads every reason and applies nothing — so
// in either binary alone some of this table is legitimately untouched.
#![allow(dead_code)]

/// Where a curated product's surface goes instead.
pub enum Instead {
    /// Absorbed as `hanzo <parent> <product> …` — the operations keep their paths
    /// and only move coordinate. Nothing is lost.
    Under(&'static str),
    /// A DIFFERENT command answers to this bare name. The gate runs the spelling,
    /// so a name held for a command that no longer exists is drift, not policy.
    /// It does NOT claim the two serve the same routes — where a shadow leaves
    /// operations unreached, `why` says which and how many.
    Claimed(&'static str),
    /// Its operations mount in this command with their own nodes:
    /// `/v1/benchmarks/catalog` is `hanzo benchmarks catalog`.
    Moved(&'static str),
    /// Nothing reaches this surface. `why` says so plainly, in one sentence a
    /// person can act on.
    Nothing,
}

/// One curated product.
pub struct Curated {
    /// The `/v1/<product>` first segment this entry decides.
    pub product: &'static str,
    pub instead: Instead,
    /// One sentence, written for whoever finds the gap and needs to know whether
    /// it was a decision.
    pub why: &'static str,
}

pub const CURATED: &[Curated] = &[
    Curated {
        product: "benchmark",
        instead: Instead::Moved("benchmarks"),
        why: "Benchmarks are one command, `hanzo benchmarks`, which holds the /v1/benchmarks \
              operations beside the benchmarks that run on this machine.",
    },
    Curated {
        product: "link",
        instead: Instead::Under("auth"),
        why: "/v1/devices/link is the AI login manager's registry of the provider accounts signed in on each machine, \
              which are credentials, so they sit beside the others under `hanzo auth`; `hanzo link` is the \
              command that links the machine itself to Hanzo ZT.",
    },
];

/// Served operations that get no command, because another command is their one
/// spelling.
pub const OMITTED: &[(&str, &str)] = &[
    ("GET", "/v1/zoo/release-index"),
    // `hanzo ci runs list` is the one list of runs, and `hanzo build --cloud` and
    // `hanzo test --cloud` are how one starts.
    ("GET", "/v1/ci/runs"),
    ("GET", "/v1/ci/runs"),
    ("POST", "/v1/ci/runs"),
    // One run's record and log are read from /v1/git.
    ("GET", "/v1/ci/runs/{id}"),
    ("GET", "/v1/ci/runs/{id}/logs"),
    // `hanzo cd releases` lists them.
    ("GET", "/v1/ci/releases"),
    // `hanzo runners list` reports the runners and their health.
    ("GET", "/v1/ci/runners"),
    ("GET", "/v1/git/pools"),
    // `hanzo dev sessions` creates, resumes and removes /v1/dev sessions.
    ("POST", "/v1/agent/sessions"),
    ("POST", "/v1/agent/sessions/{id}/resume"),
    ("DELETE", "/v1/agent/sessions/{id}"),
    // Machines belong at canonical top-level /v1/machines, not nested under /v1/science.
    ("GET", "/v1/science/machines"),
];

/// Operations whose command is not their own product: runs and workflows join
/// `ci`, runners and their declaration are `runners`, and agent coding, runs,
/// sessions and turns join `dev`.
pub fn place(product: &mut String, nodes: &mut Vec<String>, verb: &mut String) {
    let head = nodes.first().map_or(verb.as_str(), String::as_str);
    let (home, flatten) = match (product.as_str(), head) {
        ("benchmark", _) => ("benchmarks", None),
        ("git", "runs" | "workflows") => ("ci", None),
        ("git", "runners" | "pools") => ("runners", Some("pools")),
        ("agent", "coding" | "runs" | "sessions" | "turns") => ("dev", Some("coding")),
        _ => return,
    };
    if nodes.first().map(String::as_str) == flatten && flatten.is_some() {
        nodes.remove(0);
    }
    if verb == "runners" {
        *verb = "list".to_string();
    }
    *product = home.to_string();
}

/// The entry deciding this product, if it is curated at all.
pub fn curated(product: &str) -> Option<&'static Curated> {
    CURATED.iter().find(|c| c.product == product)
}

/// Paths cloud registers as a second address for an operation it serves at a
/// canonical one: `/v1/completions` is `/v1/chat/completions` under another
/// name, with the same handler and the same schema. The command keeps its
/// name; the request goes to the canonical address.
const SERVED_AT: &[(&str, &str)] = &[("/v1/completions", "/v1/chat/completions")];

/// Canonical top-level orthogonal resource namespaces promoted out of legacy
/// nested `/v1/compute/*` paths (`clusters`, `fleet`, `k8s`, `machines`, `gpus`).
const ORTHOGONAL_COMPUTE_NAMESPACES: &[&str] = &["clusters", "fleet", "k8s", "machines", "gpus"];

/// The address a request for `path` is sent to.
pub fn served_at(path: &str) -> std::borrow::Cow<'_, str> {
    if let Some((_, canonical)) = SERVED_AT.iter().find(|(alias, _)| *alias == path) {
        return std::borrow::Cow::Borrowed(canonical);
    }
    if let Some(rest) = path
        .strip_prefix("/v1/")
        .and_then(|s| s.strip_prefix("compute/"))
    {
        let head = rest.split('/').next().unwrap_or("");
        if ORTHOGONAL_COMPUTE_NAMESPACES.contains(&head) {
            return std::borrow::Cow::Owned(format!("{}{rest}", "/v1/"));
        }
    }
    std::borrow::Cow::Borrowed(path)
}

/// The command a curated product's operations are absorbed under, if any.
pub fn under(product: &str) -> Option<&'static str> {
    match curated(product) {
        Some(Curated {
            instead: Instead::Under(parent),
            ..
        }) => Some(parent),
        _ => None,
    }
}

/// Curated OUT of the tree entirely: no command is generated for it, anywhere.
/// A product absorbed by [`Instead::Under`] is NOT dropped — it moves.
pub fn dropped(product: &str) -> bool {
    matches!(curated(product), Some(c) if !matches!(c.instead, Instead::Under(_) | Instead::Moved(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completions_are_sent_to_chat_completions() {
        assert_eq!(served_at("/v1/completions"), "/v1/chat/completions");
        assert_eq!(served_at("/v1/models"), "/v1/models");
        assert_eq!(served_at("/v1/compute/clusters"), "/v1/clusters");
        assert_eq!(served_at("/v1/compute/fleet/workers"), "/v1/fleet/workers");
        assert_eq!(served_at("/v1/compute/k8s/clusters"), "/v1/k8s/clusters");
        assert_eq!(served_at("/v1/compute/machines"), "/v1/machines");
        assert_eq!(served_at("/v1/compute/gpus"), "/v1/gpus");
        assert_eq!(served_at("/v1/compute/regions"), "/v1/compute/regions");
    }

    /// Two entries for one product is two policies for one decision, and
    /// [`curated`] would silently obey the first — so it cannot exist.
    #[test]
    fn one_entry_decides_one_product() {
        let mut seen: Vec<&str> = CURATED.iter().map(|c| c.product).collect();
        let before = seen.len();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), before, "a product is curated twice");
    }

    /// The reason is the entry. One whose `why` restates the product name, or says
    /// nothing, is the comment-shaped policy this table was rebuilt to be rid of —
    /// `driftgate` prints these to a person deciding whether a gap was deliberate,
    /// and a label does not help that person.
    #[test]
    fn every_entry_gives_a_reason_a_person_can_act_on() {
        for c in CURATED {
            let why = c.why.trim();
            assert!(
                why.len() > 30 && why.split_whitespace().count() > 5,
                "{}: `why` must be a sentence, not a label — got {why:?}",
                c.product
            );
            assert!(
                !why.eq_ignore_ascii_case(c.product),
                "{}: `why` restates the product name",
                c.product
            );
        }
    }

    /// A product cannot be absorbed under itself, and the parent must be a real
    /// name — `Under("")` would generate `hanzo  machines`.
    #[test]
    fn an_absorbed_product_lands_somewhere_else() {
        for c in CURATED {
            if let Instead::Under(parent) = c.instead {
                assert!(
                    !parent.is_empty() && parent != c.product,
                    "{}: absorbed into {parent:?}",
                    c.product
                );
                assert!(under(c.product) == Some(parent) && !dropped(c.product));
            }
        }
    }
}
