//! Conservatively prune repository branches whose PRs were merged into main.
//!
//! Rust replacement for `scripts/prune_merged_pr_branches.py` (migration
//! debt issue #635). Default mode only prints candidates; `--apply` deletes
//! them and requires `GITHUB_TOKEN` with `contents:write`. Only
//! `RyuuzinnRaika/IndustrialRust1710` with `main` as its default branch is
//! ever touched, every retired head is an immutable SHA pin, and each
//! deletion is rechecked before the API call. Separate checks cannot prevent
//! concurrent ref updates or PR state changes before deletion.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::io::{self, Write};
use std::thread::sleep;
use std::time::Duration;

use serde_json::Value;

const REPO: &str = "RyuuzinnRaika/IndustrialRust1710";

/// Explicitly reviewed, superseded PR heads, replaced by later merged
/// mainline PRs or retired as disconnected duplicate implementations.
/// Each pin is immutable. Retire ONLY these exact, unchanged heads after
/// their PRs have closed. Never infer abandonment from branch age or from
/// closure alone.
const RETIRED_PR_HEADS: &[(u64, &str)] = &[
    (35, "f3effdddca3ea1829b711fac576d9dc70c7c4ba2"),
    (38, "f699c71ad6dfe484b504fd6bd6b684dc5be309be"),
    (42, "99fc2f9c4401521f72a2e42b78b440e55426b934"),
    (43, "2f4c864579b7e210716be0f5e5cfbcd09d59ce88"),
    (45, "cd843ea00a92db3276a1554e3779e95fb4c48e9e"),
    (47, "f3effdddca3ea1829b711fac576d9dc70c7c4ba2"),
    (48, "c1c75580bbee15887364d7771342c81c26ca7fd7"),
    (54, "f85561181f63cb51cc25182dc859a7e6263bc582"),
    (57, "462196d8c3ca0494e7fc33d5268ee26a73bce15f"),
    (59, "e4794b8dff08c905595a817439f877eabe5f622b"),
    (61, "fad31e5d09d8d0b163dde8408a084a50577f0b61"),
    (62, "b706f21f194b27ae6d2053fc43ae33eb5f9f37f7"),
    (70, "d7867e695c2da9a0a670210f1b4b2ee50da675cd"),
    (71, "97a89e255a985eed7ce3baf656cf9a27bef581bf"),
    (75, "0329c5947c1e673f2d3eb4bd19238c896ac4d3ba"),
    (78, "a56510fdeb5e7e6e6192290803473ee47a1d1012"),
    (80, "0c44ec15dbb0cd1721ebe4df5dd8e8827f2200aa"),
    (82, "34d2da82ab60f88e9d3d8a7c87e74bce7220fa5d"),
    (83, "84450a3ba10c63d4e09393101e102bc4a319449d"),
    (85, "638679baa5940a3245aebf914a5661072b806a8f"),
    (87, "82c1f03c43f8e63f3b3dd3598e0495c9ee1f17fa"),
    (88, "9b7916280f470963497206f42409d6bd5e566389"),
    (97, "7c5d2b4d7c6bb8f85d5f5fae9ba34c6c8c985b82"),
    (98, "cc2a74a3ef0f53aebf1146143de6b5525dd6a518"),
    (117, "f2bd80e5de9d3db14c8046d45221f9ab4a78f07d"),
    (118, "5d58eca0890cc2719d334015075b3b43c30c7fc9"),
    (121, "e10fc063689670f47b615e793b496223c3ed3efc"),
    (122, "03af198341e7857a8a5c54c13bd94fe34571656a"),
    (139, "4c8296e66055396033ecdc9878c3a59afa220432"),
    (141, "15e6bea2b632e4421156accbb10c099fc49ff284"),
    (147, "645f634ac2ff1671538fd97f9e73177cd408dede"),
    (148, "6de2b50cf89952a9dde3c19df303a902ae26d499"),
    (164, "6f1abcf6839b0722d2af8fc0a997401ce51d442c"),
    (167, "b99c9f635d1c1817e7034a5fa87bbb59eacaa515"),
    (168, "89bb13307864bec1f9dd88a6de4e4fd2c6ca08c5"),
    (169, "11bfa1d4869dd4e792905f9b54121f9704af488e"),
    (170, "e501085194be6d1ec0ca989694749614fd9194f7"),
    (171, "1a1c0c61f5331bf02bafa999766022080a10147c"),
    (173, "bc368e33d73243e380452e18463b5e21e3e4f409"),
    (176, "88c5b578794461717e04d572c0cac09db8a285b5"),
    (352, "86334e801be0bdde11bf01149a195a9e3bfca836"),
];

/// Nested PRs integrated into the indicated later main PR. All refs are
/// immutable SHA-pins and require both PRs to be merged in chronological
/// order.
const RETIRED_MERGED_STACK_HEADS: &[(u64, &str, u64)] = &[
    (36, "dfbde540e3466a99e744cee1969d85afd43a8c23", 50),
    (39, "14c8ff46eb414518fc646187cb45bbed2c06d537", 50),
    (40, "2077f22807a379c61b9e04101fd3fd8bc031595d", 50),
    (41, "125b60a2f35ade37ed9a99b704d796f4bc4ce7db", 50),
    (69, "f98adc7f6b95aba57f773c3d6052334c0c052084", 185),
    (73, "031e133e89cf74980d5133e642a80fad05312281", 185),
    (124, "696d14fe217043928dfd631f0d60bbb398089179", 116),
];

/// Reviewed B11/B14 stack: #55 first landed on main, then #60 was merged
/// back into its parent. Current main has the rail/dust/comparator/door
/// regression coverage; never replay this outdated base as a full merge.
/// (parent name, parent SHA, parent PR, child name, child SHA, child PR)
const RETIRED_LATE_STACK_PAIR: (&str, &str, u64, &str, &str, u64) = (
    "feat/b11-20-block-physics-20261021",
    "7dfca59caebab75d7a7c470392af09482cc36013",
    55,
    "feat/b11-20-redstone-signal-regression-20261021",
    "9c068fc7ea13348788f2addec76752831f235bfe",
    60,
);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    sha: String,
    pr: String,
    ancestor: bool,
}

/// Small helpers over the dynamic GitHub JSON payloads.
fn head_ref(pr: &Value) -> Option<&str> {
    pr.pointer("/head/ref")?.as_str()
}

fn head_sha(pr: &Value) -> Option<&str> {
    pr.pointer("/head/sha")?.as_str()
}

fn head_repo(pr: &Value) -> Option<&str> {
    pr.pointer("/head/repo/full_name")?.as_str()
}

fn retired_pin(number: u64) -> Option<&'static str> {
    RETIRED_PR_HEADS
        .iter()
        .find(|(pinned, _)| *pinned == number)
        .map(|(_, sha)| *sha)
}

/// A closed, unmerged PR of this repository whose head exactly matches an
/// immutable retirement pin.
fn retired_closed_pr(pr: &Value, repo: &str) -> bool {
    let Some(number) = pr["number"].as_u64() else {
        return false;
    };
    let Some(expected) = retired_pin(number) else {
        return false;
    };
    pr["state"] == "closed"
        && pr["merged_at"].is_null()
        && head_repo(pr) == Some(repo)
        && head_sha(pr) == Some(expected)
}

/// Branches that must never be deleted: the default branch, every open
/// PR head/base, and every closed-unmerged head whose live tip was not
/// independently merged to main.
fn keep_set(
    prs: &[Value],
    branches: &HashMap<&str, &str>,
    repo: &str,
    default: &str,
) -> BTreeSet<String> {
    // Ignore a closed, unmerged PR's historical head only if the exact
    // live branch tip was independently merged to main by a later PR.
    let merged_main_heads: HashMap<&str, &str> = prs
        .iter()
        .filter(|pr| {
            !pr["merged_at"].is_null()
                && pr["base"]["ref"] == default
                && head_repo(pr) == Some(repo)
        })
        .filter_map(|pr| Some((head_ref(pr)?, head_sha(pr)?)))
        .collect();
    let mut keep: BTreeSet<String> = [default.to_owned()].into_iter().collect();
    for pr in prs {
        if pr["state"] == "open" {
            if head_repo(pr) == Some(repo) {
                if let Some(name) = head_ref(pr) {
                    keep.insert(name.to_owned());
                }
            }
            if let Some(base) = pr.pointer("/base/ref").and_then(Value::as_str) {
                keep.insert(base.to_owned());
            }
        } else if pr["merged_at"].is_null() {
            let (Some(name), Some(sha)) = (head_ref(pr), head_sha(pr)) else {
                continue;
            };
            if head_repo(pr) != Some(repo) {
                continue;
            }
            if let Some(live) = branches.get(name) {
                if retired_closed_pr(pr, repo) && sha == *live {
                    continue; // Retirement applies only to the exact pinned live tip.
                }
                if sha != *live && merged_main_heads.get(name) == Some(live) {
                    continue; // Older abandoned PR, but current tip was merged to main.
                }
            }
            keep.insert(name.to_owned());
        }
    }
    keep
}

/// Merged-PR candidates plus the explicitly reviewed retirement pins.
/// Ancestry-based candidates are added by the caller because they need
/// the compare API.
fn collect_candidates(
    prs: &[Value],
    branches: &HashMap<&str, &str>,
    protected: &BTreeSet<&str>,
    keep: &BTreeSet<String>,
    repo: &str,
    default: &str,
) -> BTreeMap<String, Candidate> {
    let mut candidates: BTreeMap<String, Candidate> = BTreeMap::new();
    let pin = |_name: &str, sha: &str, pr: u64| Candidate {
        sha: sha.to_owned(),
        pr: pr.to_string(),
        ancestor: false,
    };
    for value in prs {
        if value["merged_at"].is_null() || value["base"]["ref"] != default {
            continue;
        }
        let (Some(name), Some(sha)) = (head_ref(value), head_sha(value)) else {
            continue;
        };
        if head_repo(value) != Some(repo) {
            continue;
        }
        let Some(tip) = branches.get(name) else {
            continue;
        };
        if keep.contains(name) || protected.contains(name) {
            continue;
        }
        if *tip != sha {
            continue; // The branch has moved since this PR was merged.
        }
        let Some(number) = value["number"].as_u64() else {
            continue;
        };
        candidates.insert(name.to_owned(), pin(name, sha, number));
    }
    // Exactly specified closed/superseded PR refs may also be retired.
    // They remain protected by every other open or unmerged PR using the
    // same ref.
    for value in prs {
        if !retired_closed_pr(value, repo) {
            continue;
        }
        let (Some(name), Some(sha)) = (head_ref(value), head_sha(value)) else {
            continue;
        };
        let Some(tip) = branches.get(name) else {
            continue;
        };
        if keep.contains(name) || protected.contains(name) || *tip != sha {
            continue;
        }
        let Some(number) = value["number"].as_u64() else {
            continue;
        };
        candidates.insert(name.to_owned(), pin(name, sha, number));
    }
    // Source PR merged into a feature branch before a later mainline
    // integration.
    let pr_by_number: HashMap<u64, &Value> = prs
        .iter()
        .filter_map(|pr| Some((pr["number"].as_u64()?, pr)))
        .collect();
    for (number, expected_sha, successor_number) in RETIRED_MERGED_STACK_HEADS {
        let (Some(source), Some(successor)) =
            (pr_by_number.get(number), pr_by_number.get(successor_number))
        else {
            continue;
        };
        let (Some(source_merged), Some(successor_merged)) = (
            source["merged_at"].as_str(),
            successor["merged_at"].as_str(),
        ) else {
            continue;
        };
        if successor["base"]["ref"] != default || source_merged >= successor_merged {
            continue;
        }
        if head_repo(source) != Some(repo) || head_sha(source) != Some(expected_sha) {
            continue;
        }
        let Some(name) = head_ref(source) else {
            continue;
        };
        let Some(tip) = branches.get(name) else {
            continue;
        };
        if protected.contains(name) || keep.contains(name) || *tip != *expected_sha {
            continue;
        }
        candidates.insert(name.to_owned(), pin(name, expected_sha, *number));
    }
    // Explicitly reviewed late-merged feature stack, identified by both
    // SHA and the relationship between the original main PR and its child.
    let (parent_name, parent_sha, parent_num, child_name, child_sha, child_num) =
        RETIRED_LATE_STACK_PAIR;
    let late_pair_holds = (|| -> Option<bool> {
        let parent = pr_by_number.get(&parent_num)?;
        let child = pr_by_number.get(&child_num)?;
        let parent_tip = *branches.get(parent_name)?;
        let child_tip = *branches.get(child_name)?;
        Some(
            parent["merged_at"].as_str()? < child["merged_at"].as_str()?
                && parent["base"]["ref"] == default
                && !parent["merged_at"].is_null()
                && !child["merged_at"].is_null()
                && child["base"]["ref"] == parent_name
                && head_ref(parent) == Some(parent_name)
                && head_ref(child) == Some(child_name)
                && head_sha(child) == Some(child_sha)
                && child["merge_commit_sha"].as_str() == Some(parent_sha)
                && parent_tip == parent_sha
                && child_tip == child_sha
                && !protected.contains(parent_name)
                && !protected.contains(child_name)
                && !keep.contains(parent_name)
                && !keep.contains(child_name),
        )
    })() == Some(true);
    if late_pair_holds {
        candidates.insert(
            parent_name.to_owned(),
            pin(parent_name, parent_sha, parent_num),
        );
        candidates.insert(child_name.to_owned(), pin(child_name, child_sha, child_num));
    }
    candidates
}

/// Check the shared keep set before looking for ancestor-based candidates.
fn should_check_ancestry(
    name: &str,
    candidates: &BTreeMap<String, Candidate>,
    keep: &BTreeSet<String>,
    protected: &BTreeSet<&str>,
) -> bool {
    !candidates.contains_key(name) && !keep.contains(name) && !protected.contains(name)
}

/// `GET /compare/{branch}...main` says the branch adds nothing new when it
/// is behind_by 0, its status is ahead/identical, and the merge base is
/// exactly the expected tip.
fn fully_contained(comparison: &Value, expected_sha: &str) -> bool {
    comparison["behind_by"].as_u64() == Some(0)
        && comparison["status"]
            .as_str()
            .is_some_and(|status| status == "ahead" || status == "identical")
        && comparison
            .pointer("/merge_base_commit/sha")
            .and_then(Value::as_str)
            == Some(expected_sha)
}

fn api(agent: &ureq::Agent, repo: &str, path: &str, method: &str) -> io::Result<Option<Value>> {
    let token = env::var("GITHUB_TOKEN").unwrap_or_default();
    for attempt in 0..3u64 {
        let mut request = agent
            .request(
                method,
                &format!("https://api.github.com/repos/{repo}{path}"),
            )
            .set("Accept", "application/vnd.github+json")
            .set("X-GitHub-Api-Version", "2022-11-28")
            .set("User-Agent", "IndustrialRust1710-merged-branch-pruner");
        if !token.is_empty() {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        match request.call() {
            Ok(response) => {
                let body = response
                    .into_string()
                    .map_err(|error| io::Error::other(error.to_string()))?;
                if body.is_empty() {
                    return Ok(None);
                }
                let payload: Value = serde_json::from_str(&body)
                    .map_err(|error| io::Error::other(error.to_string()))?;
                return Ok(Some(payload));
            }
            Err(ureq::Error::Status(code, _))
                if matches!(code, 500 | 502 | 503 | 504) && attempt < 2 =>
            {
                // Retry transient GitHub API errors only.
                sleep(Duration::from_secs(1 << attempt));
            }
            Err(error) => return Err(io::Error::other(error.to_string())),
        }
    }
    Err(io::Error::other("unreachable retry exhaustion"))
}

fn pages(agent: &ureq::Agent, repo: &str, path: &str) -> io::Result<Vec<Value>> {
    let mut result = Vec::new();
    for page in 1..=30 {
        let separator = if path.contains('?') { '&' } else { '?' };
        let batch = api(
            agent,
            repo,
            &format!("{path}{separator}per_page=100&page={page}"),
            "GET",
        )?
        .ok_or_else(|| io::Error::other("Expected paginated JSON list"))?;
        let batch = batch
            .as_array()
            .ok_or_else(|| io::Error::other("Expected paginated JSON list"))?
            .clone();
        let short = batch.len() < 100;
        result.extend(batch);
        if short {
            return Ok(result);
        }
    }
    Err(io::Error::other("Pagination exceeded safety limit"))
}

fn percent_encode(input: &str) -> String {
    // Refs contain '/', names are URL-safe otherwise; encode like the
    // Python quote() defaults (alphanumerics plus -_.~ stay).
    let mut out = String::new();
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn main() -> io::Result<()> {
    let mut apply = false;
    let mut repo = env::var("GITHUB_REPOSITORY").unwrap_or_default();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--apply" => apply = true,
            "--repo" => {
                repo = args.next().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "--repo needs a value")
                })?;
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown argument: {other}"),
                ));
            }
        }
    }
    if repo != REPO {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("Refusing an unexpected repository: {repo}"),
        ));
    }
    if apply && env::var("GITHUB_TOKEN").is_err() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "GITHUB_TOKEN is required for --apply",
        ));
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build();

    let repository = api(&agent, &repo, "", "GET")?
        .ok_or_else(|| io::Error::other("repository metadata unavailable"))?;
    let default_branch = repository["default_branch"]
        .as_str()
        .ok_or_else(|| io::Error::other("default_branch missing"))?
        .to_owned();
    if default_branch != "main" {
        return Err(io::Error::other(
            "Default branch changed; refusing to prune",
        ));
    }

    let prs = pages(&agent, &repo, "/pulls?state=all")?;
    let branches = pages(&agent, &repo, "/branches")?;
    let mut branches_by_name: HashMap<&str, &str> = HashMap::new();
    let mut protected: BTreeSet<&str> = BTreeSet::new();
    for branch in &branches {
        let (Some(name), Some(sha)) = (
            branch["name"].as_str(),
            branch.pointer("/commit/sha").and_then(Value::as_str),
        ) else {
            continue;
        };
        branches_by_name.insert(name, sha);
        if branch["protected"].as_bool() == Some(true) {
            protected.insert(name);
        }
    }

    let keep = keep_set(&prs, &branches_by_name, &repo, &default_branch);
    let mut candidates = collect_candidates(
        &prs,
        &branches_by_name,
        &protected,
        &keep,
        &repo,
        &default_branch,
    );

    // Also prune refs whose exact tip is reachable from main. This catches
    // squash-independent branches and obsolete refs without an associated
    // PR. The same keep set used above protects open refs and the closed,
    // unmerged heads that keep_set retains, even when tips are ancestors.
    for (name, head_sha) in &branches_by_name {
        if !should_check_ancestry(name, &candidates, &keep, &protected) {
            continue;
        }
        let path = format!(
            "/compare/{}...{}",
            percent_encode(name),
            percent_encode(&default_branch)
        );
        match api(&agent, &repo, &path, "GET") {
            Ok(Some(comparison)) => {
                if fully_contained(&comparison, head_sha) {
                    candidates.insert(
                        (*name).to_owned(),
                        Candidate {
                            sha: (*head_sha).to_owned(),
                            pr: "ancestor-of-main".to_owned(),
                            ancestor: true,
                        },
                    );
                }
            }
            Ok(None) => println!("SKIP (ancestry API unavailable): {name}"),
            Err(_) => println!("SKIP (ancestry API unavailable): {name}"),
        }
    }

    println!("Repository: {repo}");
    println!("Branches: {} PRs: {}", branches.len(), prs.len());
    println!(
        "Verified merged or explicitly retired candidates: {}",
        candidates.len()
    );
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for (name, info) in &candidates {
        writeln!(
            out,
            "{} {name} PR {}",
            if apply { "DELETE" } else { "DRY RUN" },
            info.pr
        )?;
        if !apply {
            continue;
        }
        // Recheck before deleting; a later concurrent push can still race.
        let current = api(
            &agent,
            &repo,
            &format!("/branches/{}", percent_encode(name)),
            "GET",
        );
        match current {
            Ok(Some(current)) => {
                if current["protected"].as_bool() == Some(true)
                    || current.pointer("/commit/sha").and_then(Value::as_str)
                        != Some(info.sha.as_str())
                {
                    println!("SKIP (protected or branch changed): {name}");
                    continue;
                }
                if info.ancestor {
                    let path = format!(
                        "/compare/{}...{}",
                        percent_encode(name),
                        percent_encode(&default_branch)
                    );
                    let still = api(&agent, &repo, &path, "GET")
                        .ok()
                        .flatten()
                        .is_some_and(|comparison| fully_contained(&comparison, &info.sha));
                    if !still {
                        println!("SKIP (no longer an ancestor of main): {name}");
                        continue;
                    }
                }
                match api(
                    &agent,
                    &repo,
                    &format!("/git/refs/heads/{}", percent_encode(name)),
                    "DELETE",
                ) {
                    Ok(_) => println!("DELETED: {name}"),
                    Err(error) => {
                        let text = error.to_string();
                        if text.contains("404") {
                            println!("SKIP (already missing): {name}");
                        } else if text.contains("500")
                            || text.contains("502")
                            || text.contains("503")
                            || text.contains("504")
                        {
                            println!("SKIP (transient GitHub failure): {name}");
                        } else {
                            return Err(error);
                        }
                    }
                }
            }
            Ok(None) => println!("SKIP (already missing): {name}"),
            Err(error) => {
                let text = error.to_string();
                if text.contains("404") {
                    println!("SKIP (already missing): {name}");
                } else if text.contains("500")
                    || text.contains("502")
                    || text.contains("503")
                    || text.contains("504")
                {
                    println!("SKIP (transient GitHub failure): {name}");
                } else {
                    return Err(error);
                }
            }
        }
    }
    if !apply {
        println!("No branches were deleted (dry run).");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pr(number: u64, state: &str, merged_at: Value, ref_name: &str, sha: &str) -> Value {
        json!({
            "number": number,
            "state": state,
            "merged_at": merged_at,
            "base": {"ref": "main"},
            "head": {
                "ref": ref_name,
                "sha": sha,
                "repo": {"full_name": REPO},
            },
        })
    }

    #[test]
    fn retired_closed_pr_requires_exact_pin_and_unmerged_state() {
        let pinned = retired_pin(35).unwrap();
        let closed = pr(35, "closed", Value::Null, "feat/old", pinned);
        assert!(retired_closed_pr(&closed, REPO));
        let merged = pr(
            35,
            "closed",
            json!("2026-01-01T00:00:00Z"),
            "feat/old",
            pinned,
        );
        assert!(!retired_closed_pr(&merged, REPO));
        let drifted = pr(
            35,
            "closed",
            Value::Null,
            "feat/old",
            "0".repeat(40).as_str(),
        );
        assert!(!retired_closed_pr(&drifted, REPO));
        let unpinned = pr(3600, "closed", Value::Null, "feat/other", pinned);
        assert!(!retired_closed_pr(&unpinned, REPO));
        let fork = json!({
            "number": 35, "state": "closed", "merged_at": null,
            "base": {"ref": "main"},
            "head": {"ref": "feat/old", "sha": pinned,
                     "repo": {"full_name": "someone-else/other"}},
        });
        assert!(!retired_closed_pr(&fork, REPO));
    }

    #[test]
    fn keep_protects_open_heads_and_unmerged_work_but_allows_merged_tips() {
        let merged = pr(
            10,
            "closed",
            json!("2026-01-02T00:00:00Z"),
            "feat/merged",
            "aaa",
        );
        let abandoned = pr(11, "closed", Value::Null, "feat/abandoned", "old-sha");
        let open = pr(20, "open", Value::Null, "feat/open", "bbb");
        // A later PR merged the CURRENT tip of feat/abandoned to main, so
        // the abandoned PR's stale head no longer protects the ref.
        let later_merge = pr(
            12,
            "closed",
            json!("2026-02-01T00:00:00Z"),
            "feat/abandoned",
            "aaa",
        );
        let prs = [merged, abandoned, open, later_merge];
        // The abandoned PR's historical SHA is stale, but the live tip was
        // merged by PR #10 under the same ref: it is NOT kept for that PR.
        let mut branches: HashMap<&str, &str> = HashMap::new();
        branches.insert("feat/merged", "aaa");
        branches.insert("feat/abandoned", "aaa");
        branches.insert("feat/open", "bbb");
        let keep = keep_set(&prs, &branches, REPO, "main");
        assert!(keep.contains("main"));
        assert!(keep.contains("feat/open"));
        assert!(
            !keep.contains("feat/abandoned"),
            "live tip already merged to main must not stay protected"
        );
        // A live tip that was never merged stays protected.
        let mut drifted: HashMap<&str, &str> = HashMap::new();
        drifted.insert("feat/abandoned", "someone-elses-work");
        let keep = keep_set(&prs, &drifted, REPO, "main");
        assert!(keep.contains("feat/abandoned"));
    }

    #[test]
    fn ancestry_scan_respects_closed_unmerged_pr_keep_set() {
        let prs = [pr(3600, "closed", Value::Null, "feat/closed", "aaa")];
        let branches = HashMap::from([("feat/closed", "aaa"), ("feat/other", "aaa")]);
        let protected = BTreeSet::new();
        let keep = keep_set(&prs, &branches, REPO, "main");
        let candidates = collect_candidates(&prs, &branches, &protected, &keep, REPO, "main");
        let comparison = json!({
            "behind_by": 0,
            "status": "ahead",
            "merge_base_commit": {"sha": "aaa"}
        });
        assert!(fully_contained(&comparison, "aaa"));
        assert!(keep.contains("feat/closed"));
        assert!(!should_check_ancestry(
            "feat/closed",
            &candidates,
            &keep,
            &protected
        ));
        assert!(should_check_ancestry(
            "feat/other",
            &candidates,
            &keep,
            &protected
        ));
    }

    #[test]
    fn retirement_pin_does_not_unprotect_a_changed_live_tip() {
        let pinned = retired_pin(35).unwrap();
        let retired = pr(35, "closed", Value::Null, "feat/retired", pinned);
        let changed = HashMap::from([("feat/retired", "new-tip")]);
        let protected = BTreeSet::new();
        let prs = [retired.clone()];
        let keep = keep_set(&prs, &changed, REPO, "main");
        let candidates = collect_candidates(&prs, &changed, &protected, &keep, REPO, "main");
        let comparison = json!({
            "behind_by": 0,
            "status": "ahead",
            "merge_base_commit": {"sha": "new-tip"}
        });
        assert!(fully_contained(&comparison, "new-tip"));
        assert!(keep.contains("feat/retired"));
        assert!(!candidates.contains_key("feat/retired"));
        assert!(!should_check_ancestry(
            "feat/retired",
            &candidates,
            &keep,
            &protected
        ));

        let unchanged = HashMap::from([("feat/retired", pinned)]);
        let keep = keep_set(&prs, &unchanged, REPO, "main");
        let candidates = collect_candidates(&prs, &unchanged, &protected, &keep, REPO, "main");
        assert!(!keep.contains("feat/retired"));
        assert_eq!(candidates["feat/retired"].sha, pinned);

        // Preserve the existing exception for a changed live tip that a
        // separate PR already merged into main.
        let merged = pr(
            3601,
            "closed",
            json!("2026-01-02T00:00:00Z"),
            "feat/retired",
            "new-tip",
        );
        let prs = [retired, merged];
        let keep = keep_set(&prs, &changed, REPO, "main");
        assert!(!keep.contains("feat/retired"));
        let candidates = collect_candidates(&prs, &changed, &protected, &keep, REPO, "main");
        assert_eq!(candidates["feat/retired"].sha, "new-tip");
    }

    #[test]
    fn merged_pr_candidate_requires_untouched_unprotected_tip() {
        let merged = pr(
            500,
            "closed",
            json!("2026-01-02T00:00:00Z"),
            "feat/done",
            "sha1",
        );
        let moved = pr(
            501,
            "closed",
            json!("2026-01-02T00:00:00Z"),
            "feat/moved",
            "sha-old",
        );
        let guard = pr(
            502,
            "closed",
            json!("2026-01-02T00:00:00Z"),
            "feat/guarded",
            "sha-g",
        );
        let prs = [merged, moved, guard];
        let mut branches: HashMap<&str, &str> = HashMap::new();
        branches.insert("feat/done", "sha1");
        branches.insert("feat/moved", "sha-new");
        branches.insert("feat/guarded", "sha-g");
        let mut protected: BTreeSet<&str> = BTreeSet::new();
        protected.insert("feat/guarded");
        let keep: BTreeSet<String> = ["main".to_string()].into_iter().collect();
        let candidates = collect_candidates(&prs, &branches, &protected, &keep, REPO, "main");
        assert_eq!(candidates["feat/done"].sha, "sha1");
        assert!(
            !candidates.contains_key("feat/moved"),
            "branch moved after merge"
        );
        assert!(!candidates.contains_key("feat/guarded"), "protected branch");
    }

    #[test]
    fn stack_head_retries_only_after_successor_merge_order() {
        let (number, expected_sha, successor_number) = RETIRED_MERGED_STACK_HEADS[0];
        assert_eq!(number, 36);
        // The stack source was merged into a feature branch, never into
        // main directly, so only the reviewed pin rule can retire it.
        let source = |merged_at: &str| {
            json!({
                "number": number, "state": "closed", "merged_at": merged_at,
                "base": {"ref": "feat/parent-stack"},
                "head": {"ref": "feat/nested", "sha": expected_sha,
                         "repo": {"full_name": REPO}},
            })
        };
        let successor = pr(
            successor_number,
            "closed",
            json!("2026-01-05T00:00:00Z"),
            "feat/mainline",
            "zzz",
        );
        let prs = [source("2026-01-01T00:00:00Z"), successor];
        let mut branches: HashMap<&str, &str> = HashMap::new();
        branches.insert("feat/nested", expected_sha);
        let keep: BTreeSet<String> = ["main".to_string()].into_iter().collect();
        let empty: BTreeSet<&str> = BTreeSet::new();
        let candidates = collect_candidates(&prs, &branches, &empty, &keep, REPO, "main");
        assert!(candidates.contains_key("feat/nested"));
        // Reversed chronology must refuse.
        let early_successor = pr(
            successor_number,
            "closed",
            json!("2025-12-31T00:00:00Z"),
            "feat/mainline",
            "zzz",
        );
        let prs = [source("2026-01-01T00:00:00Z"), early_successor];
        let candidates = collect_candidates(&prs, &branches, &empty, &keep, REPO, "main");
        assert!(!candidates.contains_key("feat/nested"));
    }

    #[test]
    fn late_stack_pair_needs_the_full_reviewed_relationship() {
        let (parent_name, parent_sha, parent_num, child_name, child_sha, child_num) =
            RETIRED_LATE_STACK_PAIR;
        let parent = json!({
            "number": parent_num, "state": "closed",
            "merged_at": "2026-01-01T00:00:00Z",
            "base": {"ref": "main"},
            "head": {"ref": parent_name, "sha": "parent-head",
                     "repo": {"full_name": REPO}},
        });
        let child = json!({
            "number": child_num, "state": "closed",
            "merged_at": "2026-01-02T00:00:00Z",
            "base": {"ref": parent_name},
            "merge_commit_sha": parent_sha,
            "head": {"ref": child_name, "sha": child_sha,
                     "repo": {"full_name": REPO}},
        });
        let mut branches: HashMap<&str, &str> = HashMap::new();
        branches.insert(parent_name, parent_sha);
        branches.insert(child_name, child_sha);
        let keep: BTreeSet<String> = ["main".to_string()].into_iter().collect();
        let empty: BTreeSet<&str> = BTreeSet::new();
        let candidates = collect_candidates(
            &[parent.clone(), child.clone()],
            &branches,
            &empty,
            &keep,
            REPO,
            "main",
        );
        assert!(candidates.contains_key(parent_name));
        assert!(candidates.contains_key(child_name));
        // A child merged into a different parent SHA must refuse.
        let broken_child = json!({
            "number": child_num, "state": "closed",
            "merged_at": "2026-01-02T00:00:00Z",
            "base": {"ref": parent_name},
            "merge_commit_sha": "not-the-parent-sha",
            "head": {"ref": child_name, "sha": child_sha,
                     "repo": {"full_name": REPO}},
        });
        let candidates = collect_candidates(
            &[parent, broken_child],
            &branches,
            &empty,
            &keep,
            REPO,
            "main",
        );
        assert!(!candidates.contains_key(parent_name));
        assert!(!candidates.contains_key(child_name));
    }

    #[test]
    fn fully_contained_accepts_ahead_and_identical_only() {
        let expected = "deadbeef";
        let ahead = json!({"behind_by": 0, "status": "ahead",
                          "merge_base_commit": {"sha": expected}});
        let identical = json!({"behind_by": 0, "status": "identical",
                              "merge_base_commit": {"sha": expected}});
        let diverged = json!({"behind_by": 0, "status": "diverged",
                             "merge_base_commit": {"sha": expected}});
        let behind = json!({"behind_by": 3, "status": "behind",
                           "merge_base_commit": {"sha": expected}});
        let moved_base = json!({"behind_by": 0, "status": "ahead",
                               "merge_base_commit": {"sha": "other"}});
        assert!(fully_contained(&ahead, expected));
        assert!(fully_contained(&identical, expected));
        assert!(!fully_contained(&diverged, expected));
        assert!(!fully_contained(&behind, expected));
        assert!(!fully_contained(&moved_base, expected));
    }

    #[test]
    fn percent_encode_keeps_safe_ref_names_and_escapes_slashes() {
        assert_eq!(
            percent_encode("feat/b11-20.block~1"),
            "feat%2Fb11-20.block~1"
        );
        assert_eq!(percent_encode("main"), "main");
    }
}
