//! Bundled v1.1.0 detection manifests for the supported profile families.

use std::collections::BTreeMap;

use coterm_contracts::dto::PtyState;

use super::{
    BACKGROUND_WAITING_PATTERN, Manifest, RegionName, Rule, SPINNER_ACTIVITY_PATTERN,
    TEAM_STATUS_ROW_PATTERN, TOKEN_STATS_PATTERN, alt_regex, p_any, p_contains, p_regex,
};

pub(crate) fn bundled_manifests() -> BTreeMap<String, Manifest> {
    let mut manifests = BTreeMap::new();
    manifests.insert("claude-code".to_owned(), claude_code_manifest());
    manifests.insert("codex".to_owned(), codex_manifest());
    manifests.insert("agy".to_owned(), agy_manifest());
    manifests
}

fn claude_code_manifest() -> Manifest {
    let profile = "claude-code";
    Manifest {
        profile: profile.to_owned(),
        version: "1.1.0".to_owned(),
        rules: vec![
            Rule {
                id: "claude_approval_panel".to_owned(),
                state: PtyState::ApprovalRequired,
                priority: 900,
                region: RegionName::AfterLastHorizontalRule,
                all: Some(vec![p_contains(&["esc to cancel"])]),
                any: Some(vec![
                    p_contains(&["Yes"]),
                    p_contains(&["No"]),
                    p_contains(&["Do you want to"]),
                    p_contains(&["Allow"]),
                ]),
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "claude_waiting_input".to_owned(),
                state: PtyState::WaitingInput,
                priority: 850,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(
                    r"^[ \t]*(Enter to select|Press enter to continue|Type your response|Choose an option|Select an option)\b",
                    "im",
                )]),
                any: None,
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "claude_blocked_explicit".to_owned(),
                state: PtyState::Blocked,
                priority: 820,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(
                    r"^[ \t]*(Blocked|Deadlock|Waiting for lock|Cannot proceed)\b",
                    "im",
                )]),
                any: None,
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "claude_interrupted_recovery".to_owned(),
                state: PtyState::Done,
                priority: 700,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(
                    r"^[ \t]*(Interrupted|Cancelled by user|Aborted)\b",
                    "im",
                )]),
                any: None,
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "claude_bg_agents_waiting".to_owned(),
                state: PtyState::Running,
                priority: 680,
                region: RegionName::PromptBoxBody,
                all: Some(vec![p_regex(BACKGROUND_WAITING_PATTERN, "m")]),
                any: None,
                none: None,
                profile: profile.to_owned(),
            },
            Rule {
                id: "claude_bg_team_rows".to_owned(),
                state: PtyState::Running,
                priority: 670,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(TEAM_STATUS_ROW_PATTERN, "m")]),
                any: None,
                none: None,
                profile: profile.to_owned(),
            },
            Rule {
                id: "claude_working_title_spinner".to_owned(),
                state: PtyState::Running,
                priority: 600,
                region: RegionName::OscTitle,
                all: Some(vec![p_regex(r"^[⠀-⣿]", "")]),
                any: None,
                none: None,
                profile: profile.to_owned(),
            },
            Rule {
                id: "claude_done_prompt".to_owned(),
                state: PtyState::Done,
                priority: 100,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(r"^>\s", "m")]),
                any: None,
                none: Some(vec![
                    p_regex(r"^[ \t]*esc to cancel\b", "im"),
                    p_regex(r"^[ \t]*Enter to select\b", "im"),
                    p_regex(BACKGROUND_WAITING_PATTERN, "m"),
                    p_regex(TEAM_STATUS_ROW_PATTERN, "m"),
                    p_regex(SPINNER_ACTIVITY_PATTERN, "m"),
                ]),
                profile: profile.to_owned(),
            },
        ],
    }
}

fn agy_manifest() -> Manifest {
    let profile = "agy";
    Manifest {
        profile: profile.to_owned(),
        version: "1.1.0".to_owned(),
        rules: vec![
            Rule {
                id: "agy_approval_panel".to_owned(),
                state: PtyState::ApprovalRequired,
                priority: 900,
                region: RegionName::AfterLastHorizontalRule,
                all: Some(vec![p_contains(&["esc to cancel"])]),
                any: Some(vec![
                    p_contains(&["Allow"]),
                    p_contains(&["Deny"]),
                    p_contains(&["Approve"]),
                    p_contains(&["Do you want to"]),
                    p_contains(&["Yes"]),
                    p_contains(&["No"]),
                ]),
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "agy_waiting_input".to_owned(),
                state: PtyState::WaitingInput,
                priority: 850,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(
                    r"^[ \t]*(Enter to select|Press enter to continue|Type your response|Choose an option|Select an option)\b",
                    "im",
                )]),
                any: None,
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "agy_blocked_explicit".to_owned(),
                state: PtyState::Blocked,
                priority: 820,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(
                    r"^[ \t]*(Blocked|Deadlock|Waiting for lock|Cannot proceed)\b",
                    "im",
                )]),
                any: None,
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "agy_interrupted_recovery".to_owned(),
                state: PtyState::Done,
                priority: 700,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(
                    r"^[ \t]*(Interrupted|Cancelled by user|Aborted)\b",
                    "im",
                )]),
                any: None,
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "agy_working_spinner".to_owned(),
                state: PtyState::Running,
                priority: 660,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_any(vec![
                    alt_regex(
                        r"^[ \t]*[⠀-⣿][^\n]*(?:steps ·|(?:Running|Thinking|Working|Planning|Generating|Searching|Reading|Writing|Calling|Analyzing|Executing|Waiting|Editing|Fetching|Listing|Checking|Building|Testing)\b)",
                        "im",
                    ),
                    alt_regex(SPINNER_ACTIVITY_PATTERN, "m"),
                    alt_regex(BACKGROUND_WAITING_PATTERN, "m"),
                ])]),
                any: None,
                none: None,
                profile: profile.to_owned(),
            },
            Rule {
                id: "agy_done_prompt".to_owned(),
                state: PtyState::Done,
                priority: 100,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_any(vec![
                    alt_regex(r"^>\s*$", "m"),
                    alt_regex(r"^>\s", "m"),
                ])]),
                any: None,
                none: Some(vec![
                    p_regex(r"^[ \t]*esc to cancel\b", "im"),
                    p_regex(r"^[ \t]*Enter to select\b", "im"),
                    p_regex(BACKGROUND_WAITING_PATTERN, "m"),
                    p_regex(SPINNER_ACTIVITY_PATTERN, "m"),
                    p_regex(r"[⠀-⣿]", ""),
                ]),
                profile: profile.to_owned(),
            },
        ],
    }
}

fn codex_manifest() -> Manifest {
    let profile = "codex";
    Manifest {
        profile: profile.to_owned(),
        version: "1.1.0".to_owned(),
        rules: vec![
            Rule {
                id: "codex_approval_prompt".to_owned(),
                state: PtyState::ApprovalRequired,
                priority: 900,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(
                    r"^[ \t]*(Do you want to|Would you like to|Allow|Approve)\b.*(?:\?|:)",
                    "im",
                )]),
                any: Some(vec![
                    p_contains(&["Yes"]),
                    p_contains(&["No"]),
                    p_contains(&["(y/n)"]),
                    p_contains(&["[y/n]"]),
                ]),
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "codex_waiting_input".to_owned(),
                state: PtyState::WaitingInput,
                priority: 850,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(
                    r"^[ \t]*(Enter to select|Press enter to continue|Type your response|Choose an option)\b",
                    "im",
                )]),
                any: None,
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "codex_blocked_explicit".to_owned(),
                state: PtyState::Blocked,
                priority: 820,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(
                    r"^[ \t]*(Blocked|Deadlock|Waiting for lock|Cannot proceed)\b",
                    "im",
                )]),
                any: None,
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "codex_interrupted_recovery".to_owned(),
                state: PtyState::Done,
                priority: 700,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(
                    r"^[ \t]*(Interrupted|Cancelled by user|Aborted)\b",
                    "im",
                )]),
                any: None,
                none: Some(vec![p_contains(&["```"])]),
                profile: profile.to_owned(),
            },
            Rule {
                id: "codex_bg_agents_waiting".to_owned(),
                state: PtyState::Running,
                priority: 680,
                region: RegionName::PromptBoxBody,
                all: Some(vec![p_regex(BACKGROUND_WAITING_PATTERN, "m")]),
                any: None,
                none: None,
                profile: profile.to_owned(),
            },
            Rule {
                id: "codex_bg_token_counters".to_owned(),
                state: PtyState::Running,
                priority: 670,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_any(vec![
                    alt_regex(TEAM_STATUS_ROW_PATTERN, "m"),
                    alt_regex(TOKEN_STATS_PATTERN, "m"),
                ])]),
                any: None,
                none: None,
                profile: profile.to_owned(),
            },
            Rule {
                id: "codex_working_title".to_owned(),
                state: PtyState::Running,
                priority: 600,
                region: RegionName::OscTitle,
                all: Some(vec![p_any(vec![
                    alt_regex(r"^[⠀-⣿]", ""),
                    alt_regex(r"^(Thinking|Working)(?:…|\.\.\.|$)", "i"),
                ])]),
                any: None,
                none: None,
                profile: profile.to_owned(),
            },
            Rule {
                id: "codex_done_prompt".to_owned(),
                state: PtyState::Done,
                priority: 100,
                region: RegionName::BottomNonEmpty,
                all: Some(vec![p_regex(r"^(codex>|\$)\s", "m")]),
                any: None,
                none: Some(vec![
                    p_regex(r"^[ \t]*esc to cancel\b", "im"),
                    p_regex(r"^[ \t]*Enter to select\b", "im"),
                    p_regex(BACKGROUND_WAITING_PATTERN, "m"),
                    p_regex(TEAM_STATUS_ROW_PATTERN, "m"),
                    p_regex(SPINNER_ACTIVITY_PATTERN, "m"),
                ]),
                profile: profile.to_owned(),
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_detection::{BufferSnapshot, evaluate, validate_manifest};

    fn snapshot(lines: &[&str], title: &str) -> BufferSnapshot {
        BufferSnapshot {
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
            title: title.to_owned(),
        }
    }

    #[test]
    fn agent_detection_bundled_manifests_validate_and_count_rules() {
        let manifests = bundled_manifests();
        assert_eq!(manifests.len(), 3);
        for manifest in manifests.values() {
            assert_eq!(manifest.version, "1.1.0");
            assert!(manifest.rules.len() <= crate::agent_detection::MAX_RULES);
            assert!(validate_manifest(manifest).is_ok(), "{}", manifest.profile);
            for rule in &manifest.rules {
                assert_eq!(rule.profile, manifest.profile);
            }
        }
    }

    #[test]
    fn agent_detection_bundled_claude_rules_classify_screens() {
        let manifest = claude_code_manifest();
        let approval = snapshot(&["────", "Yes", "No", "esc to cancel"], "");
        assert_eq!(
            evaluate(&approval, &manifest).unwrap().state,
            PtyState::ApprovalRequired
        );

        assert_eq!(
            evaluate(&snapshot(&["> "], ""), &manifest).unwrap().state,
            PtyState::Done
        );
        assert_eq!(
            evaluate(&snapshot(&[""], "⠋ Working"), &manifest)
                .unwrap()
                .state,
            PtyState::Running
        );
        assert_eq!(
            evaluate(&snapshot(&["Blocked on lock"], ""), &manifest)
                .unwrap()
                .state,
            PtyState::Blocked
        );
    }

    #[test]
    fn agent_detection_bundled_codex_rules_classify_screens() {
        let manifest = codex_manifest();
        assert_eq!(
            evaluate(&snapshot(&["Do you want to proceed? (y/n)"], ""), &manifest)
                .unwrap()
                .state,
            PtyState::ApprovalRequired
        );
        assert_eq!(
            evaluate(&snapshot(&["codex> "], ""), &manifest)
                .unwrap()
                .state,
            PtyState::Done
        );
        assert_eq!(
            evaluate(&snapshot(&[""], "Thinking…"), &manifest)
                .unwrap()
                .state,
            PtyState::Running
        );
        assert_eq!(
            evaluate(&snapshot(&["(2m 18s · ↓ 4.8k tokens)"], ""), &manifest)
                .unwrap()
                .state,
            PtyState::Running
        );
    }

    #[test]
    fn agent_detection_bundled_agy_rules_classify_screens() {
        let manifest = agy_manifest();
        let approval = evaluate(
            &snapshot(
                &[
                    "────",
                    "Do you want to continue?",
                    "Allow  Deny",
                    "esc to cancel",
                ],
                "",
            ),
            &manifest,
        )
        .unwrap();
        assert_eq!(approval.rule_id, "agy_approval_panel");
        assert_eq!(approval.state, PtyState::ApprovalRequired);
        assert_eq!(approval.priority, 900);
        assert_eq!(approval.region, RegionName::AfterLastHorizontalRule);
        assert_eq!(approval.manifest_version, "1.1.0");

        let waiting = evaluate(&snapshot(&["Select an option"], ""), &manifest).unwrap();
        assert_eq!(waiting.rule_id, "agy_waiting_input");
        assert_eq!(waiting.state, PtyState::WaitingInput);
        assert_eq!(waiting.priority, 850);
        assert_eq!(waiting.region, RegionName::BottomNonEmpty);

        let blocked =
            evaluate(&snapshot(&["Waiting for lock on workspace"], ""), &manifest).unwrap();
        assert_eq!(blocked.rule_id, "agy_blocked_explicit");
        assert_eq!(blocked.state, PtyState::Blocked);
        assert_eq!(blocked.priority, 820);

        let interrupted = evaluate(&snapshot(&["Cancelled by user"], ""), &manifest).unwrap();
        assert_eq!(interrupted.rule_id, "agy_interrupted_recovery");
        assert_eq!(interrupted.state, PtyState::Done);
        assert_eq!(interrupted.priority, 700);

        for active in [
            "⢿  0/5 steps · Running command... 8s",
            "⠋ 4 steps · 12s",
            "⠙ Running command",
            "⠹ Thinking",
            "⠸ Working",
            "⠼ Planning",
            "⠴ Generating",
            "⠦ Searching",
            "⠧ Reading files",
            "⠇ Writing changes",
            "⠋ Calling run_command...",
            "⠙ Analyzing results",
            "⠹ Executing tool",
            "⠸ Waiting for response",
            "⠼ Editing files",
            "⠴ Fetching documentation",
            "⠦ Listing files",
            "⠧ Checking diagnostics",
            "⠇ Building project",
            "⠏ Testing changes",
        ] {
            let working = evaluate(&snapshot(&[active], ""), &manifest).unwrap();
            assert_eq!(working.rule_id, "agy_working_spinner", "{active}");
            assert_eq!(working.state, PtyState::Running);
            assert_eq!(working.priority, 660);
            assert_eq!(working.region, RegionName::BottomNonEmpty);
        }
        for active in [
            "✻ Reading files…",
            "Waiting for 2 background agents to finish",
        ] {
            assert_eq!(
                evaluate(&snapshot(&[active], ""), &manifest)
                    .unwrap()
                    .rule_id,
                "agy_working_spinner"
            );
        }

        for prompt in [">", "> ", "> continue"] {
            let done = evaluate(&snapshot(&[prompt], ""), &manifest).unwrap();
            assert_eq!(done.rule_id, "agy_done_prompt", "{prompt}");
            assert_eq!(done.state, PtyState::Done);
            assert_eq!(done.priority, 100);
        }
    }

    #[test]
    fn agent_detection_bundled_agy_rules_cover_prompt_variants() {
        let manifest = agy_manifest();
        for prompt in ["Allow", "Deny", "Approve", "Do you want to", "Yes", "No"] {
            let screen = snapshot(&["────", prompt, "esc to cancel"], "");
            assert_eq!(
                evaluate(&screen, &manifest).map(|result| result.rule_id),
                Some("agy_approval_panel".to_owned()),
                "{prompt}"
            );
        }
        for prompt in [
            "Enter to select",
            "Press enter to continue",
            "Type your response",
            "Choose an option",
            "Select an option",
        ] {
            assert_eq!(
                evaluate(&snapshot(&[prompt], ""), &manifest).map(|result| result.rule_id),
                Some("agy_waiting_input".to_owned()),
                "{prompt}"
            );
        }
        for message in ["Blocked", "Deadlock", "Waiting for lock", "Cannot proceed"] {
            assert_eq!(
                evaluate(&snapshot(&[message], ""), &manifest).map(|result| result.rule_id),
                Some("agy_blocked_explicit".to_owned()),
                "{message}"
            );
        }
        for message in ["Interrupted", "Cancelled by user", "Aborted"] {
            assert_eq!(
                evaluate(&snapshot(&[message], ""), &manifest).map(|result| result.rule_id),
                Some("agy_interrupted_recovery".to_owned()),
                "{message}"
            );
        }
    }

    #[test]
    fn agent_detection_bundled_agy_rules_respect_anchors_and_exclusions() {
        let manifest = agy_manifest();
        for fenced in [
            vec!["────", "```text", "Yes", "esc to cancel"],
            vec!["```text", "Enter to select"],
            vec!["```text", "Blocked on lock"],
            vec!["```text", "Interrupted"],
        ] {
            assert!(
                evaluate(&snapshot(&fenced, ""), &manifest).is_none(),
                "{fenced:?}"
            );
        }

        // Status text must start a line, and approval evidence must follow the
        // last horizontal rule rather than leak in from earlier output.
        for unanchored in [
            "prefix Enter to select",
            "prefix Blocked",
            "prefix Interrupted",
            "prefix ⠋ Working",
        ] {
            assert!(evaluate(&snapshot(&[unanchored], ""), &manifest).is_none());
        }
        assert!(evaluate(&snapshot(&["esc to cancel", "────", "Yes"], ""), &manifest).is_none());
        assert!(evaluate(&snapshot(&[">hello"], ""), &manifest).is_none());
        assert!(evaluate(&snapshot(&["echo > "], ""), &manifest).is_none());

        assert!(evaluate(&snapshot(&["esc to cancel", "> "], ""), &manifest).is_none());
        assert_eq!(
            evaluate(&snapshot(&["Enter to select", "> "], ""), &manifest)
                .unwrap()
                .rule_id,
            "agy_waiting_input"
        );
        for active in [
            "Waiting for 1 background task to finish",
            "✻ Reading files…",
        ] {
            assert_eq!(
                evaluate(&snapshot(&[active, "> "], ""), &manifest)
                    .unwrap()
                    .rule_id,
                "agy_working_spinner"
            );
        }
        // A braille frame without an activity word must veto the idle prompt
        // even though it is not enough to assert Running by itself.
        assert!(evaluate(&snapshot(&["⠋", "> "], ""), &manifest).is_none());
    }

    #[test]
    fn agent_detection_bundled_background_signal_vetoes_done() {
        let manifests = bundled_manifests();
        for profile in ["claude-code", "codex", "agy"] {
            let prompt = if profile == "codex" { "codex> " } else { "> " };
            let screen = snapshot(&["✻ Waiting for 8 background agents to finish", prompt], "");
            let result = evaluate(&screen, &manifests[profile]);
            assert_eq!(result.map(|result| result.state), Some(PtyState::Running));
        }
    }
}
