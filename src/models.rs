//! The languages there are, and getting their models.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Res, data};

/// File, size and SHA-256 of the download, and the languages it is used for.
const LIST: &str = include_str!("models.txt");
/// One fixed version, which the checksums belong to.
const FROM: &str = "https://huggingface.co/TelegramMessenger/TinyASR/resolve/0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239/models";

pub struct Model {
    file: &'static str,
    size: u64,
    sha256: &'static str,
    /// Code and English name.
    pub langs: Vec<(&'static str, &'static str)>,
}

pub fn all() -> impl Iterator<Item = Model> {
    LIST.lines().filter_map(|l| {
        let mut f = l.split('\t');
        Some(Model { file: f.next()?, size: f.next()?.parse().ok()?, sha256: f.next()?, langs: f.next()?.split(',').filter_map(|l| l.split_once(':')).collect() })
    })
}

/// "ml" for "ML" or "malayalam".
pub fn code(lang: &str) -> Option<&'static str> {
    all().flat_map(|m| m.langs).find(|(c, n)| c.eq_ignore_ascii_case(lang) || n.eq_ignore_ascii_case(lang)).map(|(c, _)| c)
}

pub fn find(lang: &str) -> Option<Model> {
    all().find(|m| m.langs.iter().any(|(c, _)| *c == lang))
}

/// "Malayalam" for "ml".
pub fn name(lang: &str) -> &str {
    all().flat_map(|m| m.langs).find(|(c, _)| *c == lang).map_or(lang, |(_, n)| n)
}

impl Model {
    pub fn path(&self) -> PathBuf {
        data().join("models").join(format!("{}.tzf", self.file))
    }

    pub fn megabytes(&self) -> u64 {
        self.size.div_ceil(1_000_000)
    }

    pub fn download(&self) -> Res<()> {
        let to = self.path();
        fs::create_dir_all(to.parent().unwrap())?;
        let (gz, part) = (to.with_extension("gz.part"), to.with_extension("part"));
        let done = self.fetch(&gz).and_then(|()| {
            let ok = Command::new("gzip").arg("-dc").arg(&gz).stdout(fs::File::create(&part)?).status()?.success();
            if ok { Ok(fs::rename(&part, &to)?) } else { Err("The download could not be unpacked.".into()) }
        });
        let _ = (fs::remove_file(&gz), fs::remove_file(&part));
        done
    }

    fn fetch(&self, gz: &Path) -> Res<()> {
        let url = format!("{FROM}/{}.tzf.gz", self.file);
        if !Command::new("curl").args(["-fL", "--proto", "=https", "--progress-bar", "--retry", "3", "-o"]).arg(gz).arg(&url).status().map_err(|e| format!("curl: {e}"))?.success() {
            return Err("The download failed. Is there an internet connection?".into());
        }
        let sum = Command::new("sha256sum").arg(gz).output()?;
        if !String::from_utf8_lossy(&sum.stdout).trim_start_matches('\\').starts_with(self.sha256) {
            return Err("The download is damaged: its checksum is wrong. Try again.".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_is_whole() {
        assert_eq!(all().count(), LIST.lines().count());
        let mut codes: Vec<_> = all().flat_map(|m| m.langs).map(|(c, _)| c).collect();
        let n = codes.len();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), n, "a language is listed twice");
        assert!(all().all(|m| m.sha256.len() == 64 && m.size > 1_000_000));
        assert_eq!(name("ml"), "Malayalam");
        assert!(find("xx").is_none());
    }

    #[test]
    fn languages_by_code_or_name() {
        for l in ["ml", "ML", "malayalam", "Malayalam"] {
            assert_eq!(code(l), Some("ml"));
        }
        assert_eq!(code("xx"), None);
        assert_eq!(code(""), None);
        // no name may stand for another language's code
        assert!(all().flat_map(|m| m.langs).all(|(c, n)| code(c) == Some(c) && code(n) == Some(c)));
    }
}
