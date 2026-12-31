//! Local literal search for Cell. Keep traversal, input and result limits
//! independent. Keep each matching span visible and report incomplete coverage.
use super::*;
use std::io::Read;

const MAX_FILE: u64 = 2 << 20;
const MAX_ENTRIES: usize = 32_000;
const MAX_INPUT: u64 = 64 << 20;
const MAX_RESULT: usize = 24_000;
const TRUNCATED: &str = "[Search truncated; specify a narrower path.]";

// Keep the match whole even if the query itself exceeds the usual byte budget.
fn preview(line: &str, start: usize, len: usize) -> String {
    let end = start + len;
    let space = 400usize.saturating_sub(len);
    let after = (line.len() - end).min(space - start.min(space / 2));
    let left = line.ceil_char_boundary(start.saturating_sub(space - after));
    let right = line.floor_char_boundary(line.len().min(end + space - (start - left)));
    let prefix = if left > 0 { "…" } else { "" };
    let suffix = if right < line.len() { "…" } else { "" };
    format!("{prefix}{}{suffix}", &line[left..right])
}

#[derive(Default)]
struct Skipped {
    oversize: usize,
    unreadable: usize,
    binary: usize,
}

struct Scan<'a> {
    root: &'a Path,
    query: &'a str,
    cancel: &'a CancellationToken,
    remaining: usize,
    bytes: u64,
    result: String,
    truncated: bool,
    skipped: Skipped,
}

pub(super) fn search(
    root: &Path,
    start: PathBuf,
    query: &str,
    cancel: &CancellationToken,
) -> Result<String> {
    ensure!(
        !query.is_empty() && query.chars().count() <= 256,
        "Invalid search query"
    );
    Scan {
        root,
        query,
        cancel,
        remaining: MAX_ENTRIES,
        bytes: MAX_INPUT,
        result: String::new(),
        truncated: false,
        skipped: Skipped::default(),
    }
    .run(start)
}
impl Scan<'_> {
    fn run(mut self, start: PathBuf) -> Result<String> {
        let mut stack = vec![start];
        while let Some(path) = stack.pop() {
            self.check()?;
            let Ok(meta) = path.symlink_metadata() else {
                self.skipped.unreadable += 1;
                continue;
            };
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    continue;
                }
            }
            if meta.is_dir() {
                self.enqueue(&path, &mut stack)?;
            } else if meta.is_file() && !self.scan_file(&path, meta.len())? {
                break;
            }
        }
        let skipped = self.skipped;
        if skipped.oversize + skipped.binary + skipped.unreadable > 0 {
            self.result.push_str(&format!(
                "[Skipped: {} over 2 MiB, {} non-text, {} unreadable.]\n",
                skipped.oversize, skipped.binary, skipped.unreadable
            ));
        }
        if self.truncated {
            self.result.push_str(TRUNCATED);
        }
        if self.result.is_empty() {
            self.result.push_str("No matches in searched files.");
        }
        Ok(self.result)
    }
    fn check(&self) -> Result<()> {
        ensure!(!self.cancel.is_cancelled(), "cancelled");
        Ok(())
    }
    fn enqueue(&mut self, path: &Path, stack: &mut Vec<PathBuf>) -> Result<()> {
        let Ok(entries) = fs::read_dir(path) else {
            self.skipped.unreadable += 1;
            return Ok(());
        };
        let start = stack.len();
        for item in entries {
            self.check()?;
            if self.remaining == 0 {
                // A partial directory depends on OS enumeration order. Discard
                // that directory as a unit, keeping admitted siblings intact.
                stack.truncate(start);
                self.truncated = true;
                return Ok(());
            }
            self.remaining -= 1;
            let Ok(item) = item else {
                self.skipped.unreadable += 1;
                continue;
            };
            if !matches!(
                item.file_name().to_str(),
                Some(".git" | "target" | "node_modules" | ".venv")
            ) {
                stack.push(item.path());
            }
        }
        // LIFO stack, so pop the lexically first path next.
        stack[start..].sort_unstable_by(|a, b| b.cmp(a));
        Ok(())
    }
    fn emit(&mut self, line: &str) -> bool {
        if self.result.len() + line.len() + 1 + TRUNCATED.len() + 128 > MAX_RESULT {
            self.truncated = true;
            return false;
        }
        self.result.push_str(line);
        self.result.push('\n');
        true
    }
    fn scan_file(&mut self, path: &Path, size: u64) -> Result<bool> {
        let name = path.strip_prefix(self.root)?.display().to_string();
        if name.contains(self.query) && !self.emit(&name) {
            return Ok(false);
        }
        if size > MAX_FILE {
            self.skipped.oversize += 1;
            return Ok(true);
        }
        if size > self.bytes {
            self.truncated = true;
            return Ok(true);
        }
        let Ok(file) = fs::File::open(path) else {
            self.skipped.unreadable += 1;
            return Ok(true);
        };
        let mut data = Vec::with_capacity(size as usize);
        let limit = self.bytes.min(MAX_FILE);
        let read = file.take(limit).read_to_end(&mut data);
        self.bytes -= data.len() as u64;
        if read.is_err() || data.len() as u64 != size {
            self.truncated = true;
            return Ok(true);
        }
        let Some(text) = std::str::from_utf8(&data)
            .ok()
            .filter(|s| !s.contains('\0'))
        else {
            self.skipped.binary += 1;
            return Ok(true);
        };
        for (i, line) in text.lines().enumerate() {
            if i % 256 == 0 {
                self.check()?;
            }
            if let Some(start) = line.find(self.query)
                && !self.emit(&format!(
                    "{name}:{}: {}",
                    i + 1,
                    preview(line, start, self.query.len())
                ))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_order_binary_and_ignored_directories() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("z"), "match")?;
        fs::create_dir(root.join("target"))?;
        fs::write(root.join("target/irrelevant"), "match")?;
        fs::write(root.join("b"), b"match\xff")?;
        fs::write(root.join("a"), "0\nmatch")?;
        assert_eq!(
            search(root, root.into(), "match", &CancellationToken::new())?,
            "a:2: match\nz:1: match\n[Skipped: 0 over 2 MiB, 1 non-text, 0 unreadable.]\n"
        );
        Ok(())
    }
    #[test]
    fn multibyte_results_are_bounded_and_end_on_record_boundaries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("log"),
            format!("{}\n", "观测".repeat(190)).repeat(120),
        )?;
        let text = search(root, root.into(), "观测", &CancellationToken::new())?;
        assert!(text.len() <= MAX_RESULT && text.ends_with(TRUNCATED));
        assert!(text.strip_suffix(TRUNCATED).unwrap().ends_with('\n'));
        Ok(())
    }

    #[test]
    fn context_around_match_never_splits_utf8_or_discards_a_long_query() {
        for needle in ["needle".into(), "🌎".repeat(256)] {
            for (left, right) in [(0, 800), (801, 0), (500, 500), (1, 3)] {
                let line = format!("{}{}{}", "好".repeat(left), needle, "🧩".repeat(right));
                let snippet = preview(&line, line.find(&needle).unwrap(), needle.len());
                assert!(snippet.contains(&needle));
                assert!(snippet.len() <= needle.len().max(400) + 6);
                if line.len() <= 400 {
                    assert_eq!(line, snippet);
                }
            }
        }
    }
    #[test]
    fn coverage_is_distinct_from_an_empty_result() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let run = || search(root, root.into(), "needle", &CancellationToken::new());
        assert_eq!(run()?, "No matches in searched files.");
        fs::write(root.join("long"), format!("{}needle", "x".repeat(500)))?;
        fs::File::create(root.join("large"))?.set_len(MAX_FILE + 1)?;
        let result = run()?;
        assert!(result.contains("needle") && result.contains("1 over 2 MiB"));
        Ok(())
    }
    #[test]
    fn oversized_directory_does_not_choose_arbitrary_entries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for f in ["z", "a", "m"] {
            fs::write(dir.path().join(f), "hit")?;
        }
        let token = CancellationToken::new();
        let result = Scan {
            root: dir.path(),
            query: "hit",
            cancel: &token,
            remaining: 2,
            bytes: MAX_INPUT,
            result: String::new(),
            truncated: false,
            skipped: Skipped::default(),
        }
        .run(dir.path().into())?;
        assert_eq!(result, TRUNCATED);
        Ok(())
    }
}
