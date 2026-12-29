//! Nothing goes online without a user action. This pins every place in the
//! core's source that can open a network connection; a new one must be added
//! here on purpose (and to the README's "what goes online").
#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                sources(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    #[test]
    fn network_access_is_pinned() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut files = Vec::new();
        sources(crates, &mut files);
        let mut hits: Vec<String> = files
            .iter()
            .filter(|f| !f.ends_with("privacy.rs"))
            .filter(|f| {
                let s = std::fs::read_to_string(f).unwrap();
                ["reqwest::", "\"curl\"", "TcpStream::connect", "UdpSocket::bind"].iter().any(|n| s.contains(n))
            })
            .map(|f| f.strip_prefix(crates).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        hits.sort();
        assert_eq!(
            hits,
            [
                "ltc-core/src/asr.rs",            // model download (models.download, a click)
                "ltc-core/src/calendar.rs",       // the calendar the user configured
                "ltc-core/src/gitlab.rs",         // the GitLab instance the user configured (gitlab.*)
                "ltc-core/src/google.rs",         // Google OAuth, Google Calendar and Gmail (google.*, calendar.*, gmail.*)
                "ltc-core/src/summary/mod.rs",    // the AI assistant the user configured (summary.*)
            ]
        );
    }
}
