#[derive(Default, serde::Serialize)]
pub(super) struct DiagnosticFacts {
    codex_history_boundaries_unavailable: bool,
}

impl DiagnosticFacts {
    pub(super) fn observe(&mut self, text: &str) {
        self.codex_history_boundaries_unavailable |=
            text == "Codex canonical history boundaries are unavailable";
    }

    pub(super) fn merge(&mut self, other: Self) {
        self.codex_history_boundaries_unavailable |= other.codex_history_boundaries_unavailable;
    }
}

#[test]
fn response_facts_are_closed_and_exact() {
    let mut facts = super::DiagnosticFacts::default();
    facts.observe("prefix Codex canonical history boundaries are unavailable suffix");
    assert!(!facts.codex.codex_history_boundaries_unavailable);
    facts.observe("Codex canonical history boundaries are unavailable");
    assert!(facts.codex.codex_history_boundaries_unavailable);
}
