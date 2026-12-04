//! The README's keyboard reference must match the in-app action registry exactly, so the
//! documentation can never drift from the keys WorkStack really binds.

use workstack_cli::ui::WORKSTACK_ACTIONS;

const README: &str = include_str!("../README.md");

/// `(keys, label)` rows between the `keys:begin` / `keys:end` markers.
fn documented() -> Vec<(Vec<String>, String)> {
    let start = README
        .find("<!-- keys:begin -->")
        .expect("README has a keys:begin marker");
    let end = README
        .find("<!-- keys:end -->")
        .expect("README has a keys:end marker");
    README[start..end]
        .lines()
        .filter(|line| line.starts_with("| `"))
        .map(|line| {
            let cols: Vec<&str> = line.trim_matches('|').split(" | ").map(str::trim).collect();
            let keys = cols[0]
                .split('`')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect();
            (keys, cols[1].to_string())
        })
        .collect()
}

/// The keys an action shows in the table (chords as one `g f` cap).
fn registry_keys(keys: &[&str], chord: bool) -> Vec<String> {
    if chord {
        vec![keys.join(" ")]
    } else {
        keys.iter().map(|k| (*k).to_string()).collect()
    }
}

#[test]
fn every_documented_key_matches_the_registry() {
    let rows = documented();
    assert!(!rows.is_empty(), "README keyboard table is empty");
    for (keys, label) in &rows {
        let action = WORKSTACK_ACTIONS
            .iter()
            .find(|a| a.label == label)
            .unwrap_or_else(|| panic!("README documents unknown action {label:?}"));
        assert_eq!(
            keys,
            &registry_keys(action.keys, action.leader.is_some()),
            "README keys for {label:?} drifted from the registry"
        );
    }
}

#[test]
fn every_registry_action_is_documented() {
    let rows = documented();
    for action in WORKSTACK_ACTIONS {
        let keys = registry_keys(action.keys, action.leader.is_some());
        assert!(
            rows.iter().any(|(k, l)| l == action.label && *k == keys),
            "README is missing {:?} ({})",
            action.label,
            keys.join(" / ")
        );
    }
    assert_eq!(
        rows.len(),
        WORKSTACK_ACTIONS.len(),
        "README lists extra rows"
    );
}

#[test]
fn prose_uses_the_current_keys() {
    // Keys that moved: Checkpoint is `K` (so `k` always scrolls), Board/Review use H/L and h/l.
    for stale in [
        "Checkpoint (`k`)",
        "`[` / `]` status move",
        "Day switcher (`[` / `]`)",
    ] {
        assert!(!README.contains(stale), "README still says {stale}");
    }
    for current in ["Checkpoint (`K`)", "`H` / `L`", "`O` in the browser"] {
        assert!(README.contains(current), "README should mention {current}");
    }
}
