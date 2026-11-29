//! Phase 7 of capability options (docs/plans/capability-options.md): the platform's settings
//! that are not in any record, declared on the capabilities that own them and saved through
//! their existing writes. Each is a [`Saved`] group, on home only: model defaults (`models`,
//! `model-defaults`), AI agent limits (`ai-agents`, `agents-config`) and landing approval
//! (`land`, `land-approval`). Their values come from the group's read, as the signed-in person.

use super::options::{
    Choices, Connection, Kind, On, Options, Pattern, SaveInto, Saved, Setting, Source, hint,
    optional, toggle,
};

/// A model slot: a choice from the model catalog.
const fn slot(path: &'static str, label: &'static str) -> Setting {
    Setting {
        path,
        label,
        hint: "",
        kind: Kind::Choice {
            choices: Choices::From(Source::Models),
            default: None,
        },
        optional: false,
        shown_if: None,
    }
}

const PLANNER_DEFAULT: &str = "Unset: the planner default.";

/// `models`: the default model for each role and each planner kind.
pub const MODELS: Options = Options {
    on: On::Entry,
    effect: "",
    summary: &[],
    settings: &[],
    connections: &[Connection::Saved(Saved {
        id: "defaults",
        label: "Model defaults",
        hint: "What a run uses when it names no model. A bare provider name means its model \
               for the slot's tier. A run can still choose its own.",
        action: "model-defaults",
        read: "ai_agents_models",
        from: &[
            ("set.planner", "defaults.planner.model"),
            ("set.executor", "defaults.executor.model"),
            ("set.mechanical", "defaults.mechanical.model"),
            ("set.summary", "defaults.summary.model"),
            ("set.planner_integrate", "defaults.planner_integrate.model"),
            ("set.planner_docs", "defaults.planner_docs.model"),
            ("set.planner_fix", "defaults.planner_fix.model"),
            ("set.planner_design", "defaults.planner_design.model"),
        ],
        into: SaveInto::Change,
        home: true,
        settings: &[
            slot("set.planner", "Planner"),
            slot("set.executor", "Executor"),
            slot("set.mechanical", "Mechanical"),
            slot("set.summary", "Summary"),
            hint(
                optional(slot("set.planner_integrate", "Integrate planner")),
                PLANNER_DEFAULT,
            ),
            hint(
                optional(slot("set.planner_docs", "Docs planner")),
                PLANNER_DEFAULT,
            ),
            hint(
                optional(slot("set.planner_fix", "Fix planner")),
                PLANNER_DEFAULT,
            ),
            hint(
                optional(slot("set.planner_design", "Design planner")),
                PLANNER_DEFAULT,
            ),
        ],
    })],
    checks: &[],
    rules: &[],
    attention: None,
};

/// A whole number from `min` to `max`, written without sign or leading zeros.
const fn whole(s: &str, min: u64, max: u64) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 2 || (b.len() > 1 && b[0] == b'0') {
        return false;
    }
    let mut n = 0u64;
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            return false;
        }
        n = n * 10 + (b[i] - b'0') as u64;
        i += 1;
    }
    n >= min && n <= max
}

fn live_runs(s: &str) -> bool {
    whole(s, 1, 64)
}
fn per_planner(s: &str) -> bool {
    whole(s, 1, 16)
}
fn reserve(s: &str) -> bool {
    whole(s, 0, 63)
}

const fn limit(
    path: &'static str,
    label: &'static str,
    hint: &'static str,
    regex: &'static str,
    check: fn(&str) -> bool,
) -> Setting {
    Setting {
        path,
        label,
        hint,
        kind: Kind::Text {
            mono: true,
            pattern: Some(Pattern { regex, check }),
            max: 2,
        },
        optional: false,
        shown_if: None,
    }
}

/// `ai-agents`: the concurrency caps.
pub const AI_AGENTS: Options = Options {
    on: On::Entry,
    effect: "",
    summary: &[],
    settings: &[],
    connections: &[Connection::Saved(Saved {
        id: "limits",
        label: "Concurrency caps",
        hint: "How many runs may be live at once. A run beyond a cap stays queued and starts \
               as slots free.",
        action: "agents-config",
        read: "ai_agents_config",
        from: &[],
        into: SaveInto::Numbers,
        home: true,
        settings: &[
            limit(
                "max_live_runs",
                "Live runs",
                "Live runs of every role at once: 1 to 64.",
                "^(?:[1-9]|[1-5][0-9]|6[0-4])$",
                live_runs,
            ),
            limit(
                "max_executors_per_planner",
                "Executors per planner",
                "Executors one planner may run at once: 1 to 16.",
                "^(?:[1-9]|1[0-6])$",
                per_planner,
            ),
            limit(
                "executor_reserve",
                "Executor reserve",
                "Slots planners leave free for executors, less than live runs: 0 to 63.",
                "^(?:[0-9]|[1-5][0-9]|6[0-3])$",
                reserve,
            ),
        ],
    })],
    checks: &[],
    rules: &[],
    attention: None,
};

/// `land`: whether every landing waits for a person's approval.
pub const LAND: Options = Options {
    on: On::Entry,
    effect: "",
    summary: &[],
    settings: &[],
    connections: &[Connection::Saved(Saved {
        id: "approval",
        label: "Landing approval",
        hint: "Landings that change what the gate runs always wait for approval.",
        action: "land-approval",
        read: "app_land_approval",
        from: &[],
        into: SaveInto::Target,
        home: true,
        settings: &[hint(
            toggle("on", "Every landing waits for approval"),
            "After its tests, a landing waits for a person's passkey before it merges.",
        )],
    })],
    checks: &[],
    rules: &[],
    attention: None,
};
