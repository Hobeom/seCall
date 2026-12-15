//! A moved project leaves the old transcript behind, and the session goes on
//! in a new file with the same name. Ingest only the longest copy, so the
//! result does not depend on which one the directory walk returns first.
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Duplicate {
    /// Every byte of `path` is also at the start of `by`.
    Superseded { path: PathBuf, by: PathBuf },
    /// `path` stops matching `longest` at byte `offset`.
    Diverged {
        path: PathBuf,
        longest: PathBuf,
        offset: u64,
    },
}

/// Returns the paths to ingest, in their original order, and what happened to
/// the others. `key` names the session a file holds. `eligible` is asked only
/// about files that share a key, so it may open them.
pub fn resolve_duplicates(
    paths: Vec<PathBuf>,
    key: impl Fn(&Path) -> String,
    eligible: impl Fn(&Path) -> bool,
) -> (Vec<PathBuf>, Vec<Duplicate>) {
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, path) in paths.iter().enumerate() {
        let key = key(path);
        if !key.is_empty() {
            groups.entry(key).or_default().push(i);
        }
    }

    let mut dropped: HashMap<usize, Duplicate> = HashMap::new();
    for members in groups.into_values().filter(|m| m.len() > 1) {
        let mut copies: Vec<(u64, usize)> = members
            .into_iter()
            .filter(|&i| eligible(&paths[i]))
            .filter_map(|i| Some((std::fs::metadata(&paths[i]).ok()?.len(), i)))
            .collect();
        copies.sort_by(|(a_len, a), (b_len, b)| {
            b_len.cmp(a_len).then_with(|| paths[*a].cmp(&paths[*b]))
        });
        let Some(&(_, longest)) = copies.first() else {
            continue;
        };
        let mut previous = longest;
        for &(len, i) in &copies[1..] {
            // The same path listed twice sorts next to itself.
            let listed_twice = paths[i] == paths[previous];
            previous = i;
            let difference = if listed_twice {
                None
            } else {
                // An unreadable copy stays in the list so that ingest reports it.
                let Ok(difference) = first_difference(&paths[longest], &paths[i], len) else {
                    continue;
                };
                difference
            };
            let duplicate = match difference {
                None => Duplicate::Superseded {
                    path: paths[i].clone(),
                    by: paths[longest].clone(),
                },
                Some(offset) => Duplicate::Diverged {
                    path: paths[i].clone(),
                    longest: paths[longest].clone(),
                    offset,
                },
            };
            dropped.insert(i, duplicate);
        }
    }

    let mut kept = Vec::with_capacity(paths.len() - dropped.len());
    let mut duplicates = Vec::with_capacity(dropped.len());
    for (i, path) in paths.into_iter().enumerate() {
        match dropped.remove(&i) {
            Some(duplicate) => duplicates.push(duplicate),
            None => kept.push(path),
        }
    }
    (kept, duplicates)
}

/// Offset of the first byte where `shorter` differs from the start of `longer`.
fn first_difference(longer: &Path, shorter: &Path, len: u64) -> std::io::Result<Option<u64>> {
    let mut long = File::open(longer)?;
    let mut short = File::open(shorter)?.take(len);
    let mut a = vec![0u8; 64 * 1024];
    let mut b = vec![0u8; 64 * 1024];
    let mut offset = 0u64;
    loop {
        let n = short.read(&mut a)?;
        if n == 0 {
            return Ok(None);
        }
        long.read_exact(&mut b[..n])?;
        if let Some(i) = a[..n].iter().zip(&b[..n]).position(|(x, y)| x != y) {
            return Ok(Some(offset + i as u64));
        }
        offset += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stem(path: &Path) -> String {
        path.file_stem().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn longest_copy_wins_in_either_order() {
        let dir = tempfile::tempdir().unwrap();
        let write = |project: &str, name: &str, body: &str| {
            let path = dir.path().join(project).join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
            path
        };
        let old = write("old", "s.jsonl", "one\ntwo\n");
        let new = write("new", "s.jsonl", "one\ntwo\nthree\n");
        let diverged = write("fork", "s.jsonl", "one\nTWO\n");
        let same = write("copy", "s.jsonl", "one\ntwo\nthree\n");
        let other = write("old", "t.jsonl", "one\n");

        for paths in [
            vec![old.clone(), other.clone(), new.clone(), diverged.clone()],
            vec![diverged.clone(), new.clone(), other.clone(), old.clone()],
        ] {
            let (kept, mut dropped) = resolve_duplicates(paths, stem, |_| true);
            dropped.sort_by_key(|d| matches!(d, Duplicate::Diverged { .. }));
            assert!(kept.contains(&new) && kept.contains(&other) && kept.len() == 2);
            assert_eq!(
                dropped,
                [
                    Duplicate::Superseded {
                        path: old.clone(),
                        by: new.clone()
                    },
                    Duplicate::Diverged {
                        path: diverged.clone(),
                        longest: new.clone(),
                        offset: 4
                    },
                ]
            );
        }

        // Equal copies: the path order decides, not the walk order.
        for paths in [[new.clone(), same.clone()], [same.clone(), new.clone()]] {
            let (kept, _) = resolve_duplicates(paths.to_vec(), stem, |_| true);
            assert_eq!(kept, std::slice::from_ref(&same));
        }

        let (kept, dropped) = resolve_duplicates(vec![old.clone(), new.clone()], stem, |_| false);
        assert_eq!(kept, [old, new.clone()]);
        assert!(dropped.is_empty());

        // A path listed twice is one copy, reported once.
        let twice = vec![diverged.clone(), new.clone(), diverged.clone(), new.clone()];
        let (kept, dropped) = resolve_duplicates(twice, stem, |_| true);
        assert_eq!(kept, [new]);
        let reported = dropped
            .iter()
            .filter(|d| matches!(d, Duplicate::Diverged { .. }));
        assert_eq!(reported.count(), 1);
    }
}
