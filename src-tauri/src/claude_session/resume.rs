//! Chat session resume support.
//!
//! Parses conversation history from the output_log (persisted [USER_MESSAGE],
//! [AI_RESPONSE], and [SYSTEM_NOTE] blocks) and builds a replay prompt for
//! resuming interrupted sessions.

/// Role of a conversation turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnRole {
    User,
    Assistant,
    /// System-injected note (e.g., workflow generation results, idle markers).
    SystemNote,
}

/// A single turn in a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationTurn {
    pub role: TurnRole,
    pub content: String,
}

/// Parse [USER_MESSAGE], [AI_RESPONSE], and [SYSTEM_NOTE] blocks from an output_log string.
///
/// Returns turns in the order they appear. Ignores any text outside of
/// recognized marker blocks (e.g., [SESSION_START] markers, stray text).
pub fn parse_conversation(output_log: &str) -> Vec<ConversationTurn> {
    let mut turns = Vec::new();
    let mut remaining = output_log;

    while !remaining.is_empty() {
        // Find the next marker — whichever comes first
        let user_pos = remaining.find("[USER_MESSAGE]");
        let ai_pos = remaining.find("[AI_RESPONSE]");
        let note_pos = remaining.find("[SYSTEM_NOTE]");

        // Find the earliest marker position
        let earliest = [user_pos, ai_pos, note_pos].iter().filter_map(|p| *p).min();

        match earliest {
            None => break,
            Some(pos) => {
                if user_pos == Some(pos) {
                    if let Some(turn) =
                        extract_block(remaining, "[USER_MESSAGE]", "[/USER_MESSAGE]")
                    {
                        turns.push(ConversationTurn {
                            role: TurnRole::User,
                            content: turn.content,
                        });
                        remaining = turn.rest;
                    } else {
                        break;
                    }
                } else if ai_pos == Some(pos) {
                    if let Some(turn) = extract_block(remaining, "[AI_RESPONSE]", "[/AI_RESPONSE]")
                    {
                        turns.push(ConversationTurn {
                            role: TurnRole::Assistant,
                            content: turn.content,
                        });
                        remaining = turn.rest;
                    } else {
                        break;
                    }
                } else if note_pos == Some(pos) {
                    if let Some(turn) = extract_block(remaining, "[SYSTEM_NOTE]", "[/SYSTEM_NOTE]")
                    {
                        turns.push(ConversationTurn {
                            role: TurnRole::SystemNote,
                            content: turn.content,
                        });
                        remaining = turn.rest;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
    }

    turns
}

/// Result of extracting a block from the string.
struct ExtractedBlock<'a> {
    content: String,
    rest: &'a str,
}

/// Extract content between open_tag and close_tag, returning the content
/// and the remainder of the string after the close tag.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn extract_block<'a>(
    input: &'a str,
    open_tag: &str,
    close_tag: &str,
) -> Option<ExtractedBlock<'a>> {
    let start = input.find(open_tag)?;
    let content_start = start + open_tag.len();
    let close_pos = input[content_start..].find(close_tag)?;
    let content = input[content_start..content_start + close_pos]
        .trim()
        .to_string();
    let rest_start = content_start + close_pos + close_tag.len();
    Some(ExtractedBlock {
        content,
        rest: &input[rest_start..],
    })
}

/// Default maximum character limit for the replay prompt context.
const DEFAULT_MAX_CHARS: usize = 100_000;

/// Build a replay prompt from conversation history.
///
/// Formats the conversation as XML-tagged context with instructions for Claude
/// to continue naturally. Truncates oldest turns (keeping the first user message)
/// if the total exceeds `max_chars`.
pub fn build_replay_prompt(turns: &[ConversationTurn], max_chars: Option<usize>) -> String {
    if turns.is_empty() {
        return String::new();
    }

    let limit = max_chars.unwrap_or(DEFAULT_MAX_CHARS);

    // Format all turns
    let formatted_turns: Vec<String> = turns
        .iter()
        .map(|turn| {
            let tag = match turn.role {
                TurnRole::User => "user",
                TurnRole::Assistant => "assistant",
                TurnRole::SystemNote => "system_note",
            };
            format!("<{}>\n{}\n</{}>", tag, turn.content, tag)
        })
        .collect();

    // If everything fits, use all turns
    let full_history = formatted_turns.join("\n");
    if full_history.len() <= limit {
        return format_replay_prompt(&full_history, turns);
    }

    // Importance-weighted truncation: score each turn, keep highest-value ones
    // within budget. Always keeps first and last turns.
    let total_turns = formatted_turns.len();
    let mut scored: Vec<(usize, f64)> = turns
        .iter()
        .enumerate()
        .map(|(i, turn)| {
            let mut score: f64 = 0.0;

            // First and last turns always kept
            if i == 0 || i == total_turns - 1 {
                score += 100.0;
            }

            // Messages with errors/failures are important context
            let content_lower = turn.content.to_lowercase();
            if content_lower.contains("error")
                || content_lower.contains("failed")
                || content_lower.contains("panic")
            {
                score += 5.0;
            }

            // Messages with file modifications are important
            if content_lower.contains("edit")
                || content_lower.contains("write")
                || content_lower.contains("modified")
            {
                score += 3.0;
            }

            // Messages with verification results carry high signal
            if content_lower.contains("verification")
                || content_lower.contains("verdict")
                || content_lower.contains("confidence")
            {
                score += 4.0;
            }

            // Recent messages are more important (exponential recency weight)
            let recency = (i as f64) / (total_turns as f64);
            score += recency * 10.0;

            (i, score)
        })
        .collect();

    // Sort by score descending, greedily select turns within budget
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    let mut budget = limit;
    let mut selected_indices: Vec<usize> = Vec::new();

    for (idx, _score) in &scored {
        let turn_len = formatted_turns[*idx].len() + 1; // +1 for newline
        if turn_len <= budget {
            budget -= turn_len;
            selected_indices.push(*idx);
        }
    }

    // Always include first and last turns, even if they exceed remaining budget.
    // These are essential for conversation continuity.
    if !selected_indices.contains(&0) {
        selected_indices.push(0);
    }
    if total_turns > 1 && !selected_indices.contains(&(total_turns - 1)) {
        selected_indices.push(total_turns - 1);
    }

    // Sort selected indices to preserve conversation order
    selected_indices.sort();

    // Build truncated history, inserting gap markers where turns were skipped
    let mut parts: Vec<String> = Vec::new();
    let mut last_included = None;
    for &idx in &selected_indices {
        if let Some(last) = last_included {
            if idx > last + 1 {
                // Gap — insert truncation marker
                parts.push("[... conversation truncated ...]".to_string());
            }
        }
        parts.push(formatted_turns[idx].clone());
        last_included = Some(idx);
    }

    let truncated_history = parts.join("\n");
    format_replay_prompt(&truncated_history, turns)
}

/// Format the final replay prompt with instructions.
fn format_replay_prompt(history: &str, turns: &[ConversationTurn]) -> String {
    let last_role_instruction = match turns.last().map(|t| &t.role) {
        Some(TurnRole::User) => "The last message was from the user — respond to it.",
        Some(TurnRole::SystemNote) => {
            "The last entry is a system note indicating the conversation is idle. \
             Do NOT produce any output. Do NOT ask questions, offer next steps, or \
             summarize anything. Simply wait silently for the user to send a new message."
        }
        Some(TurnRole::Assistant) | None => {
            "The last message was from you. Wait for the user's next message."
        }
    };

    format!(
        "You are continuing a conversation that was interrupted by a system restart. \
Below is the conversation history. Continue as if the conversation never stopped. \
Do NOT repeat or summarize the previous conversation — just pick up where you left off.\n\
{}\n\n\
<conversation_history>\n\
{}\n\
</conversation_history>",
        last_role_instruction, history
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_empty() {
        let turns = parse_conversation("");
        assert!(turns.is_empty());
    }

    #[test]
    fn test_parse_single_user_message() {
        let log = "\n[USER_MESSAGE]\nHello world\n[/USER_MESSAGE]\n";
        let turns = parse_conversation(log);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].role, TurnRole::User);
        assert_eq!(turns[0].content, "Hello world");
    }

    #[test]
    fn test_parse_conversation_roundtrip() {
        let log = "\n[USER_MESSAGE]\nWhat is Rust?\n[/USER_MESSAGE]\n\
                   \n[AI_RESPONSE]\nRust is a systems programming language.\n[/AI_RESPONSE]\n\
                   \n[USER_MESSAGE]\nTell me more\n[/USER_MESSAGE]\n\
                   \n[AI_RESPONSE]\nRust focuses on safety and performance.\n[/AI_RESPONSE]\n";

        let turns = parse_conversation(log);
        assert_eq!(turns.len(), 4);
        assert_eq!(turns[0].role, TurnRole::User);
        assert_eq!(turns[0].content, "What is Rust?");
        assert_eq!(turns[1].role, TurnRole::Assistant);
        assert_eq!(turns[1].content, "Rust is a systems programming language.");
        assert_eq!(turns[2].role, TurnRole::User);
        assert_eq!(turns[2].content, "Tell me more");
        assert_eq!(turns[3].role, TurnRole::Assistant);
        assert_eq!(turns[3].content, "Rust focuses on safety and performance.");
    }

    #[test]
    fn test_build_replay_prompt_basic() {
        let turns = vec![
            ConversationTurn {
                role: TurnRole::User,
                content: "Hello".to_string(),
            },
            ConversationTurn {
                role: TurnRole::Assistant,
                content: "Hi there!".to_string(),
            },
        ];

        let prompt = build_replay_prompt(&turns, None);
        assert!(prompt.contains("<conversation_history>"));
        assert!(prompt.contains("<user>\nHello\n</user>"));
        assert!(prompt.contains("<assistant>\nHi there!\n</assistant>"));
        assert!(prompt.contains("Wait for the user's next message"));
    }

    #[test]
    fn test_build_replay_prompt_last_user() {
        let turns = vec![
            ConversationTurn {
                role: TurnRole::User,
                content: "Hello".to_string(),
            },
            ConversationTurn {
                role: TurnRole::Assistant,
                content: "Hi!".to_string(),
            },
            ConversationTurn {
                role: TurnRole::User,
                content: "What time is it?".to_string(),
            },
        ];

        let prompt = build_replay_prompt(&turns, None);
        assert!(prompt.contains("respond to it"));
    }

    #[test]
    fn test_build_replay_prompt_empty() {
        let prompt = build_replay_prompt(&[], None);
        assert!(prompt.is_empty());
    }

    #[test]
    fn test_parse_ignores_stray_text() {
        let log = "Some stray text here\n[SESSION_START:1]\n\
                   [USER_MESSAGE]\nHello\n[/USER_MESSAGE]\n\
                   random noise\n\
                   [AI_RESPONSE]\nWorld\n[/AI_RESPONSE]\n";

        let turns = parse_conversation(log);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].content, "Hello");
        assert_eq!(turns[1].content, "World");
    }

    #[test]
    fn test_parse_system_notes() {
        let log = "[USER_MESSAGE]\nCreate a workflow\n[/USER_MESSAGE]\n\
                   [AI_RESPONSE]\nHere's the workflow plan...\n[/AI_RESPONSE]\n\
                   [SYSTEM_NOTE]\n[SYSTEM NOTE: Workflow generated. Conversation is idle.]\n[/SYSTEM_NOTE]\n";

        let turns = parse_conversation(log);
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].role, TurnRole::User);
        assert_eq!(turns[1].role, TurnRole::Assistant);
        assert_eq!(turns[2].role, TurnRole::SystemNote);
        assert!(turns[2].content.contains("idle"));
    }

    #[test]
    fn test_replay_prompt_system_note_idle() {
        let turns = vec![
            ConversationTurn {
                role: TurnRole::User,
                content: "Create a workflow".to_string(),
            },
            ConversationTurn {
                role: TurnRole::Assistant,
                content: "Here's the plan...".to_string(),
            },
            ConversationTurn {
                role: TurnRole::SystemNote,
                content: "Workflow generated. Conversation is idle.".to_string(),
            },
        ];

        let prompt = build_replay_prompt(&turns, None);
        assert!(prompt.contains("<system_note>"));
        assert!(prompt.contains("Do NOT produce any output"));
        assert!(prompt.contains("wait silently"));
    }

    #[test]
    fn test_truncation_keeps_first_and_last() {
        // Create enough turns to exceed a small budget
        let mut turns = vec![ConversationTurn {
            role: TurnRole::User,
            content: "FIRST MESSAGE".to_string(),
        }];
        for i in 0..20 {
            turns.push(ConversationTurn {
                role: TurnRole::Assistant,
                content: format!("Middle response {}: {}", i, "x".repeat(100)),
            });
        }
        turns.push(ConversationTurn {
            role: TurnRole::User,
            content: "LAST MESSAGE".to_string(),
        });

        // Budget small enough to force truncation but large enough for first+last
        let prompt = build_replay_prompt(&turns, Some(500));
        assert!(
            prompt.contains("FIRST MESSAGE"),
            "First turn must be preserved"
        );
        assert!(
            prompt.contains("LAST MESSAGE"),
            "Last turn must be preserved"
        );
    }

    #[test]
    fn test_truncation_inserts_gap_markers() {
        let mut turns = Vec::new();
        for i in 0..10 {
            turns.push(ConversationTurn {
                role: if i % 2 == 0 {
                    TurnRole::User
                } else {
                    TurnRole::Assistant
                },
                content: format!("Turn {} content: {}", i, "y".repeat(80)),
            });
        }

        // Small budget: can't fit all 10 turns
        let prompt = build_replay_prompt(&turns, Some(600));
        assert!(
            prompt.contains("[... conversation truncated ...]"),
            "Gap marker should appear when turns are skipped"
        );
    }

    #[test]
    fn test_truncation_prefers_error_messages() {
        let turns = vec![
            ConversationTurn {
                role: TurnRole::User,
                content: "Start".to_string(),
            },
            ConversationTurn {
                role: TurnRole::Assistant,
                content: format!("Normal response: {}", "a".repeat(100)),
            },
            ConversationTurn {
                role: TurnRole::User,
                content: format!("Got an error: {}", "b".repeat(100)),
            },
            ConversationTurn {
                role: TurnRole::Assistant,
                content: format!("Another normal response: {}", "c".repeat(100)),
            },
            ConversationTurn {
                role: TurnRole::User,
                content: "Final question".to_string(),
            },
        ];

        // Budget that can fit ~3 turns but not all 5
        let prompt = build_replay_prompt(&turns, Some(450));
        // Error message should be prioritized over normal messages
        assert!(
            prompt.contains("Got an error"),
            "Error-containing turn should be preserved over normal turns"
        );
    }

    #[test]
    fn test_truncation_tiny_budget_still_has_first_last() {
        let turns = vec![
            ConversationTurn {
                role: TurnRole::User,
                content: "Hello".to_string(),
            },
            ConversationTurn {
                role: TurnRole::Assistant,
                content: "World".to_string(),
            },
        ];

        // Even with absurdly small budget, first and last should be included
        let prompt = build_replay_prompt(&turns, Some(1));
        assert!(prompt.contains("Hello"));
        assert!(prompt.contains("World"));
    }
}
