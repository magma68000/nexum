//! Retention (backlog NX-050, spec §7.3).
//!
//! The retained suffix contains **at minimum the last user message and the
//! trailing assistant messages** (everything that follows the last user
//! message: answer, tool results). The summarized prefix is *stable*
//! between two successive compactions: the next summary is built *from the
//! previous summary* (rolling), KV-cache compatible.

/// Role of a message in the compactable history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// System message.
    System,
    /// User message.
    User,
    /// Assistant message.
    Assistant,
    /// Tool result.
    Tool,
}

/// Compact view of a message (role + estimated size) — the engine projects
/// its history onto it before asking for a retention plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactMessage {
    /// Role.
    pub role: Role,
    /// Estimated tokens.
    pub tokens: u32,
}

/// Retention plan: cut index.
///
/// Returns the index `split` such that `messages[split..]` is the retained
/// suffix and `messages[..split]` the prefix to summarize.
///
/// - history too short (< 3 messages) or last user at the front → `0`:
///   nothing to summarize, everything is kept;
/// - otherwise, last user message found → cut just before it (it is kept
///   along with everything that follows);
/// - no user message → cut before the 2 last messages (recent assistant
///   exchanges).
#[must_use]
pub fn plan_retention(messages: &[CompactMessage]) -> usize {
    let len = messages.len();
    if len < 3 {
        return 0;
    }
    match messages.iter().rposition(|m| m.role == Role::User) {
        Some(i) => i,
        None => len.saturating_sub(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: Role, tokens: u32) -> CompactMessage {
        CompactMessage { role, tokens }
    }

    /// NX-050: the suffix contains the last user message + the trailing
    /// assistant messages.
    #[test]
    fn suffix_keeps_last_user_and_trailing_assistants() {
        let messages = vec![
            msg(Role::System, 100),
            msg(Role::User, 50),
            msg(Role::Assistant, 80),
            msg(Role::User, 60),
            msg(Role::Assistant, 90),
            msg(Role::Tool, 200),
            msg(Role::Assistant, 120),
        ];
        let split = plan_retention(&messages);
        // The last user is at index 3: the cut is just before it.
        assert_eq!(split, 3);
        let suffix = &messages[split..];
        assert_eq!(suffix[0].role, Role::User);
        // And everything else (assistant, tool, assistant) is kept.
        assert!(suffix.iter().any(|m| m.role == Role::Assistant));
    }

    /// Without a user message: the last two exchanges are kept.
    #[test]
    fn without_user_keeps_last_two() {
        let messages = vec![
            msg(Role::Assistant, 50),
            msg(Role::Assistant, 60),
            msg(Role::Assistant, 70),
            msg(Role::Assistant, 80),
        ];
        let split = plan_retention(&messages);
        assert_eq!(split, 2);
        assert_eq!(
            &messages[split..],
            &[msg(Role::Assistant, 70), msg(Role::Assistant, 80)]
        );
    }

    /// Short history: nothing to summarize (split = 0, everything is kept).
    #[test]
    fn short_history_is_kept_whole() {
        assert_eq!(plan_retention(&[]), 0);
        assert_eq!(plan_retention(&[msg(Role::User, 10)]), 0);
        assert_eq!(
            plan_retention(&[msg(Role::System, 10), msg(Role::User, 10)]),
            0
        );
    }

    /// Last user at the front: no prefix to summarize.
    #[test]
    fn leading_user_means_nothing_to_summarize() {
        let messages = vec![
            msg(Role::User, 50),
            msg(Role::Assistant, 80),
            msg(Role::Tool, 200),
        ];
        assert_eq!(plan_retention(&messages), 0);
    }
}
