/// What a project's `.kx.toml` may say about skills. It can only narrow:
/// how far a skill is trusted is for the user to decide, with
/// `kx skills add --trust` or `kx skills trust`.
#[derive(Debug, Clone, Default)]
pub struct PermissionPolicy {
    pub blocked_skills: Vec<String>,
}

impl PermissionPolicy {
    pub fn is_blocked(&self, skill_name: &str) -> bool {
        self.blocked_skills.iter().any(|b| b == skill_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_skills_match_by_name() {
        let policy = PermissionPolicy {
            blocked_skills: vec!["bad-skill".to_string()],
        };
        assert!(policy.is_blocked("bad-skill"));
        assert!(!policy.is_blocked("good-skill"));
        assert!(!PermissionPolicy::default().is_blocked("bad-skill"));
    }
}
