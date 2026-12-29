use serde::{Deserialize, Serialize};

/// Instance-wide limits on adapter features. An enabled feature still requires
/// the original token, scope and request-level permissions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeatureSettings {
    /// List and decide cross-provider identity candidates.
    pub identity_inference: bool,
    /// Include known/familiar flags on recall and familiarity hints in social context.
    pub recognition: bool,
    /// Look up QQ group encounters on explicitly authorized adapters.
    pub encounters: bool,
    /// Submit memory feedback and read its history.
    pub feedback: bool,
    /// Allow explicit semantic/deep recall over granted historical sources.
    pub history_semantic: bool,
    /// Versioned person facts, independent of the profile prompt.
    pub person_facts: bool,
    pub episodes: bool,
    pub relationship: bool,
    pub relationship_trends: bool,
    pub relationship_events: bool,
    pub followups: bool,
    pub conversation_policy: bool,
    pub room_terms: bool,
    pub persona_state: bool,
    pub feedback_ranking: bool,
    pub timeline: bool,
    /// Explicit multi-hop search, separate from direct links in ordinary recall.
    pub graph_search: bool,
}

impl Default for FeatureSettings {
    fn default() -> Self {
        Self {
            identity_inference: true,
            recognition: true,
            encounters: true,
            feedback: true,
            history_semantic: true,
            person_facts: true,
            episodes: true,
            relationship: true,
            relationship_trends: true,
            relationship_events: true,
            followups: true,
            conversation_policy: true,
            room_terms: true,
            persona_state: true,
            feedback_ranking: true,
            timeline: true,
            graph_search: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::settings::Settings;
    use serde_json::{from_value, json};

    #[test]
    fn missing_features_preserve_existing_behavior_and_unknown_keys_fail() {
        let legacy = from_value::<Settings>(json!({})).unwrap();
        assert_eq!(
            json!(legacy.features),
            json!({"identity_inference":true, "recognition":true, "encounters":true,
                    "feedback":true, "history_semantic":true, "person_facts":true,
                    "episodes":true, "relationship":true, "timeline":true, "graph_search":true,
                    "relationship_trends":true,"relationship_events":true,"followups":true,
                    "conversation_policy":true,"room_terms":true,"persona_state":true,"feedback_ranking":true})
        );
        let partial = from_value::<Settings>(json!({"features":{"feedback":false}})).unwrap();
        let mut expected = legacy.features;
        expected.feedback = false;
        assert_eq!(partial.features, expected);
        assert!(from_value::<Settings>(json!({"features":{"feedbacks":false}})).is_err());
        assert!(from_value::<Settings>(json!({"features":{"recognition":"false"}})).is_err());
    }
}
