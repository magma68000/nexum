//! Rétention (backlog NX-050, spec §7.3).
//!
//! Le suffixe conservé contient **au minimum le dernier message utilisateur
//! et les derniers messages assistant** (tout ce qui suit le dernier message
//! utilisateur : réponse, résultats d'outils). Le préfixe résumé est *stable*
//! entre deux compactions successives : le résumé suivant est construit *à
//! partir du résumé précédent* (rolling), compatible cache KV.

/// Rôle d'un message dans l'historique compactable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Message de système.
    System,
    /// Message utilisateur.
    User,
    /// Message assistant.
    Assistant,
    /// Résultat d'outil.
    Tool,
}

/// Vue compacte d'un message (rôle + taille estimée) — le moteur projette
/// son historique dessus avant de demander un plan de rétention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactMessage {
    /// Rôle.
    pub role: Role,
    /// Tokens estimés.
    pub tokens: u32,
}

/// Plan de rétention : indice de coupe.
///
/// Retourne l'indice `split` tel que `messages[split..]` est le suffixe
/// conservé et `messages[..split]` le préfixe à résumer.
///
/// - historique trop court (< 3 messages) ou dernier utilisateur en tête →
///   `0` : rien à résumer, tout est conservé ;
/// - sinon, dernier message utilisateur trouvé → coupe juste avant lui (il est
///   conservé avec tout ce qui le suit) ;
/// - aucun message utilisateur → coupe avant les 2 derniers messages
///   (échanges assistant récents).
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

    /// NX-050 : le suffixe contient le dernier message utilisateur + les
    /// derniers messages assistant.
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
        // Le dernier user est à l'indice 3 : la coupe est juste avant.
        assert_eq!(split, 3);
        let suffix = &messages[split..];
        assert_eq!(suffix[0].role, Role::User);
        // Et tout le reste (assistant, tool, assistant) est conservé.
        assert!(suffix.iter().any(|m| m.role == Role::Assistant));
    }

    /// Sans message utilisateur : les 2 derniers échanges sont conservés.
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

    /// Historique court : rien à résumer (split = 0, tout est conservé).
    #[test]
    fn short_history_is_kept_whole() {
        assert_eq!(plan_retention(&[]), 0);
        assert_eq!(plan_retention(&[msg(Role::User, 10)]), 0);
        assert_eq!(
            plan_retention(&[msg(Role::System, 10), msg(Role::User, 10)]),
            0
        );
    }

    /// Dernier utilisateur en tête : aucun préfixe à résumer.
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
