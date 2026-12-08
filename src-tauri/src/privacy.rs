pub const PRIVACY_VERSION: &str = "0.2.0";
pub const PRIVACY_TITLE: &str = "BookKeepAI 0.2.0 隐私政策";
pub const PRIVACY_EFFECTIVE_DATE: &str = "2026-11-05";

pub fn privacy_text() -> String {
    include_str!("privacy.txt").replace("\r\n", "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ships_the_versioned_offline_policy() {
        let text = privacy_text();
        assert!(text.starts_with(&format!(
            "{PRIVACY_TITLE}\n\n版本 {PRIVACY_VERSION} · {PRIVACY_EFFECTIVE_DATE}\n\n"
        )));
        assert!(text.contains("%LOCALAPPDATA%\\BookKeepAI"));
        assert!(text.contains("\n\n十、版本与更新\n\n"));
    }
}
