//! The GitHub API tools (`gh_*`): issues, pull requests, projects.

use embra_tool_macro::embra_tool;
use embra_tools_core::{DispatchError, USER_AGENT};
use schemars::JsonSchema;
use serde::Deserialize;

use super::git::resolve_github_token;
use crate::db::WardsonDbClient;
use crate::tools::registry::DispatchContext;

/// A request to the GitHub API (#37): the brain's shared client (the
/// compiled-in roots and the redirect policy of `crate::net`: the same
/// origin only, so the bearer never travels to a third host; one pool for
/// each reading of the roots, #36), the user agent and the token. Every `gh_*` request is
/// built here and nowhere else.
fn github_request(method: reqwest::Method, token: &str, url: &str) -> reqwest::RequestBuilder {
    crate::net::shared()
        .request(method, url)
        .header("User-Agent", USER_AGENT)
        .header("Authorization", format!("Bearer {token}"))
}

/// GET a GitHub API document. A transport failure is `Failed to fetch
/// <what>: …`, a non-2xx `GitHub API error: <status>`, an undecodable
/// body `Failed to parse GitHub response: …` — the three shapes the simple
/// read tools answered with, in one place.
async fn github_get(token: &str, url: &str, what: &str) -> Result<serde_json::Value, String> {
    Ok(github_get_page(token, url, what).await?.0)
}

/// `github_get` for a list: its page, and whether GitHub has more than the
/// page (its `Link` header names a `next` page), read before the body is
/// taken. GitHub sends no count of the whole list.
async fn github_get_page(token: &str, url: &str, what: &str) -> Result<(serde_json::Value, bool), String> {
    github_get_list(token, url, what).await.map(|(body, last)| (body, last.is_some()))
}

/// The same with the number of the last page, `None` where no page follows.
async fn github_get_list(token: &str, url: &str, what: &str) -> Result<(serde_json::Value, Option<Behind>), String> {
    let resp = github_request(reqwest::Method::GET, token, url)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch {what}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GitHub API error: {}", resp.status()));
    }
    let last = pages_behind(resp.headers().get("link").and_then(|value| value.to_str().ok()));
    let body = resp.json().await.map_err(|e| format!("Failed to parse GitHub response: {e}"))?;
    Ok((body, last))
}

/// The pages behind the first one of a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behind {
    /// Up to the page of this number.
    UpTo(u64),
    /// At least one: GitHub names no last page where it did not count them.
    Uncounted,
}

/// What a `Link` header says of the pages behind this one.
fn pages_behind(link: Option<&str>) -> Option<Behind> {
    let of = |rel: &str| {
        let part = link?.split(',').find(|part| part.split(';').skip(1).any(|param| param.trim() == rel))?;
        let url = part.split(';').next()?.trim().trim_start_matches('<').trim_end_matches('>');
        Some(url.split(['?', '&']).find_map(|param| param.strip_prefix("page=")).and_then(|number| number.parse::<u64>().ok()))
    };
    of("rel=\"next\"")?;
    Some(of("rel=\"last\"").flatten().map_or(Behind::Uncounted, |last| Behind::UpTo(last.max(2))))
}

/// A list's first line: the rows this page holds, and when GitHub has more,
/// that this is its first page. The lists printed the page's length as the
/// repository's count, ten at most (the same as the GitLab lists, the swarm
/// tracker's #19).
fn list_header(label: &str, repo: &str, shown: usize, more: bool) -> String {
    if more { format!("=== {label}: {repo} ({shown} shown, the first page: GitHub has more) ===\n") } else { format!("=== {label}: {repo} ({shown}) ===\n") }
}

/// The URL of a repository's open issues or pull requests: GitHub's
/// largest page.
fn list_url(repo: &str, kind: &str) -> String {
    format!("https://api.github.com/repos/{repo}/{kind}?state=open&per_page=100")
}

/// The label names and the assignee logins of an issue or a pull request.
fn labels_and_assignees(item: &serde_json::Value) -> (Vec<&str>, Vec<&str>) {
    let names = |key: &str, field: &str| -> Vec<&str> {
        item.get(key)
            .and_then(|arr| arr.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.get(field).and_then(|n| n.as_str())).collect())
            .unwrap_or_default()
    };
    (names("labels", "name"), names("assignees", "login"))
}

/// Fetch GitHub issues via API.
pub async fn gh_issues(db: &WardsonDbClient, repo: &str) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };

    let (issues, more) = match github_get_page(&token, &list_url(repo, "issues"), "issues").await {
        Ok(page) => page,
        Err(e) => return e,
    };
    let issues: Vec<serde_json::Value> = match serde_json::from_value(issues) {
        Ok(v) => v,
        Err(e) => return format!("Failed to parse GitHub response: {}", e),
    };
    issue_list_text(repo, &issues, more)
}

/// A page of open issues as the tool answers it. GitHub's issues endpoint
/// lists the open pull requests too, each an issue with a `pull_request`
/// key: they are left out and counted (`gh_prs` lists them).
fn issue_list_text(repo: &str, page: &[serde_json::Value], more: bool) -> String {
    let issues: Vec<&serde_json::Value> = page.iter().filter(|item| item.get("pull_request").is_none()).collect();
    let pulls = page.len() - issues.len();
    let left_out = match pulls {
        0 => String::new(),
        1 => "  (1 pull request on the page left out: gh_prs lists them)\n".to_string(),
        n => format!("  ({n} pull requests on the page left out: gh_prs lists them)\n"),
    };
    if issues.is_empty() {
        return if more {
            format!("No open issues on the first page for {repo}: GitHub has more.\n{left_out}")
        } else {
            format!("No open issues for {repo}.\n{left_out}").trim_end().to_string()
        };
    }
    let mut output = list_header("Open Issues", repo, issues.len(), more);
    output.push_str(&left_out);
    for issue in issues {
        let number = issue.get("number").and_then(|v| v.as_u64()).unwrap_or(0);
        let title = issue.get("title").and_then(|v| v.as_str()).unwrap_or("?");
        let (labels, _) = labels_and_assignees(issue);
        let label_str = if labels.is_empty() {
            String::new()
        } else {
            format!(" [{}]", labels.join(", "))
        };
        output.push_str(&format!("  #{} {}{}\n", number, title, label_str));
    }
    output
}

/// Fetch the conversation-thread comments on an issue or PR. GitHub stores
/// both behind `/repos/<repo>/issues/<number>/comments` — the `/pulls/.../comments`
/// endpoint returns review comments on the diff, not the conversation tab.
///
/// Returns a list of `{ id, author, created_at, body }` objects. A thread
/// that cannot be read does not fail the parent view, and is a sentence in
/// the list's place: an empty list would say that nobody has commented.
async fn fetch_issue_thread_comments(token: &str, repo: &str, number: u32) -> Thread {
    thread_at(token, &format!("https://api.github.com/repos/{repo}/issues/{number}/comments")).await
}

/// The conversation of an issue or a pull request, as a view shows it.
struct Thread {
    comments: serde_json::Value,
    /// Which comments are not among them, where some are not.
    left_out: Option<String>,
}

impl Thread {
    /// The view with the thread in it, and behind it what the thread lacks.
    fn in_view(self, mut view: serde_json::Value) -> serde_json::Value {
        view["comments"] = self.comments;
        if let Some(left_out) = self.left_out {
            view["comments_left_out"] = serde_json::Value::String(left_out);
        }
        view
    }
}

/// The comments behind `url`. GitHub lists the oldest first, a hundred to a
/// page, and takes no other order: of a thread of more than two pages the
/// last two are read, its newest comments, and the number of older ones is
/// said. So is what could not be read, beside what was.
async fn thread_at(token: &str, url: &str) -> Thread {
    let page = |number: u64| {
        let url = format!("{url}?per_page={COMMENTS_A_PAGE}&page={number}");
        async move { github_get_list(token, &url, "comments").await }
    };
    let oldest = |first: serde_json::Value, why: String| Thread { comments: thread_comments(Ok(first)), left_out: Some(format!("only the oldest {COMMENTS_A_PAGE} comments are shown: {why}")) };
    let (first, last) = match page(1).await {
        Ok((first, None)) => return Thread { comments: thread_comments(Ok(first)), left_out: None },
        Ok((first, Some(Behind::Uncounted))) => return oldest(first, "there are newer ones, and GitHub did not say how many".to_string()),
        Ok((first, Some(Behind::UpTo(last)))) => (first, last),
        Err(why) => return Thread { comments: thread_comments(Err(why)), left_out: None },
    };
    // Two pages are the whole thread; of more, the two newest.
    let before = async { if last == 2 { Ok(first.clone()) } else { page(last - 1).await.map(|(page, _)| page) } };
    let (before, newest) = tokio::join!(before, async { page(last).await.map(|(page, _)| page) });
    let list = |page: Result<serde_json::Value, String>| match page {
        Ok(serde_json::Value::Array(comments)) => Ok(comments),
        Ok(_) => Err("the server's answer is no list".to_string()),
        Err(why) => Err(why),
    };
    let older = (last > 2).then(|| format!("the oldest {} comments are not shown", (last - 2) * COMMENTS_A_PAGE));
    let (comments, unread) = match (list(before), list(newest)) {
        (Ok(mut before), Ok(newest)) => {
            before.extend(newest);
            (before, None)
        }
        (Ok(before), Err(why)) => (before, Some(format!("the newest comments, behind these, could not be read: {why}"))),
        (Err(why), Ok(newest)) => (newest, Some(format!("{COMMENTS_A_PAGE} comments before these could not be read: {why}"))),
        (Err(why), Err(_)) => return oldest(first, format!("the newer ones could not be read: {why}")),
    };
    let left_out: Vec<String> = older.into_iter().chain(unread).collect();
    Thread { comments: thread_comments(Ok(serde_json::Value::Array(comments))), left_out: (!left_out.is_empty()).then(|| left_out.join("; ")) }
}

/// GitHub's largest page.
const COMMENTS_A_PAGE: u64 = 100;

/// The thread as a view shows it, from the server's answer.
fn thread_comments(answer: Result<serde_json::Value, String>) -> serde_json::Value {
    let raw = match answer {
        Ok(serde_json::Value::Array(raw)) => raw,
        Ok(_) => return serde_json::json!("(could not be read: the server's answer is no list)"),
        Err(why) => return serde_json::json!(format!("(could not be read: {why})")),
    };
    raw.into_iter()
        .map(|c| {
            serde_json::json!({
                "id": c.get("id").and_then(|v| v.as_u64()),
                "author": c.get("user").and_then(|u| u.get("login")).and_then(|l| l.as_str()),
                "created_at": c.get("created_at").and_then(|v| v.as_str()),
                "body": c.get("body").and_then(|v| v.as_str()),
            })
        })
        .collect()
}

/// View a single GitHub issue with its comment thread.
pub async fn gh_issue_view(db: &WardsonDbClient, repo: &str, number: u32) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };

    let repo = repo.trim();

    let issue_url = format!("https://api.github.com/repos/{}/issues/{}", repo, number);
    let issue = match github_get(&token, &issue_url, "issue").await {
        Ok(v) => v,
        Err(e) => return e,
    };

    // GitHub returns PRs from the /issues/ endpoint too (they carry a
    // `pull_request` field). Redirect the caller to the PR tool so they get
    // head/base/merge state instead of a silently truncated view.
    if issue.get("pull_request").is_some() {
        return format!(
            "Item #{} in {} is a pull request, not an issue — use gh_pr_view for the full PR view.",
            number, repo
        );
    }

    let thread = fetch_issue_thread_comments(&token, repo, number).await;
    let (labels, assignees) = labels_and_assignees(&issue);

    let result = thread.in_view(serde_json::json!({
        "number": issue.get("number").and_then(|v| v.as_u64()),
        "title": issue.get("title").and_then(|v| v.as_str()),
        "state": issue.get("state").and_then(|v| v.as_str()),
        "author": issue.get("user").and_then(|u| u.get("login")).and_then(|l| l.as_str()),
        "created_at": issue.get("created_at").and_then(|v| v.as_str()),
        "updated_at": issue.get("updated_at").and_then(|v| v.as_str()),
        "closed_at": issue.get("closed_at").and_then(|v| v.as_str()),
        "labels": labels,
        "assignees": assignees,
        "body": issue.get("body").and_then(|v| v.as_str()),
    }));
    serde_json::to_string_pretty(&result).unwrap_or_else(|_| "Failed to format issue".into())
}

/// Fetch GitHub PRs via API.
pub async fn gh_prs(db: &WardsonDbClient, repo: &str) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };

    let (prs, more) = match github_get_page(&token, &list_url(repo, "pulls"), "PRs").await {
        Ok(page) => page,
        Err(e) => return e,
    };
    let prs: Vec<serde_json::Value> = match serde_json::from_value(prs) {
        Ok(v) => v,
        Err(e) => return format!("Failed to parse GitHub response: {}", e),
    };
    if prs.is_empty() {
        return format!("No open PRs for {}.", repo);
    }
    let mut output = list_header("Open PRs", repo, prs.len(), more);
    for pr in &prs {
        let number = pr.get("number").and_then(|v| v.as_u64()).unwrap_or(0);
        let title = pr.get("title").and_then(|v| v.as_str()).unwrap_or("?");
        let user = pr
            .get("user")
            .and_then(|u| u.get("login"))
            .and_then(|l| l.as_str())
            .unwrap_or("?");
        output.push_str(&format!("  #{} {} (by {})\n", number, title, user));
    }
    output
}

/// View a single GitHub pull request with its conversation-thread comments.
pub async fn gh_pr_view(db: &WardsonDbClient, repo: &str, number: u32) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };

    let repo = repo.trim();

    let pr_url = format!("https://api.github.com/repos/{}/pulls/{}", repo, number);
    let pr = match github_get(&token, &pr_url, "PR").await {
        Ok(v) => v,
        Err(e) => return e,
    };

    let thread = fetch_issue_thread_comments(&token, repo, number).await;
    let (labels, assignees) = labels_and_assignees(&pr);

    let result = thread.in_view(serde_json::json!({
        "number": pr.get("number").and_then(|v| v.as_u64()),
        "title": pr.get("title").and_then(|v| v.as_str()),
        "state": pr.get("state").and_then(|v| v.as_str()),
        "author": pr.get("user").and_then(|u| u.get("login")).and_then(|l| l.as_str()),
        "created_at": pr.get("created_at").and_then(|v| v.as_str()),
        "updated_at": pr.get("updated_at").and_then(|v| v.as_str()),
        "closed_at": pr.get("closed_at").and_then(|v| v.as_str()),
        "merged_at": pr.get("merged_at").and_then(|v| v.as_str()),
        "labels": labels,
        "assignees": assignees,
        "head_ref": pr.get("head").and_then(|h| h.get("ref")).and_then(|r| r.as_str()),
        "base_ref": pr.get("base").and_then(|b| b.get("ref")).and_then(|r| r.as_str()),
        "merged": pr.get("merged").and_then(|v| v.as_bool()),
        "mergeable": pr.get("mergeable").and_then(|v| v.as_bool()),
        "draft": pr.get("draft").and_then(|v| v.as_bool()),
        "body": pr.get("body").and_then(|v| v.as_str()),
    }));
    serde_json::to_string_pretty(&result).unwrap_or_else(|_| "Failed to format PR".into())
}

/// Create a GitHub issue. A body not given is sent empty, as before.
pub async fn gh_issue_create(db: &WardsonDbClient, repo: &str, title: &str, body: Option<&str>) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };

    let repo = repo.trim();
    let title = title.trim();
    let body = body.map(str::trim).unwrap_or("");

    let url = format!("https://api.github.com/repos/{}/issues", repo);
    let payload = serde_json::json!({
        "title": title,
        "body": body,
    });

    match github_request(reqwest::Method::POST, &token, &url)
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) => {
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return format!("GitHub API error {}: {}", status, body);
            }
            let issue: serde_json::Value = match resp.json().await {
                Ok(v) => v,
                Err(e) => return format!("Failed to parse GitHub response: {}", e),
            };
            let number = issue.get("number").and_then(|v| v.as_u64()).unwrap_or(0);
            let html_url = issue.get("html_url").and_then(|v| v.as_str()).unwrap_or("");
            format!("Issue #{} created: {}\n{}", number, title, html_url)
        }
        Err(e) => format!("Failed to create issue: {}", e),
    }
}

/// Post a comment on a GitHub issue or PR. GitHub's comment endpoint treats
/// PRs as issues for comment purposes (both types share the same API), so
/// `gh_issue_comment` and `gh_pr_comment` both route through this helper.
async fn post_github_comment(
    token: &str,
    repo: &str,
    number: u32,
    body: &str,
) -> Result<(u64, String), String> {
    let url = format!(
        "https://api.github.com/repos/{}/issues/{}/comments",
        repo, number
    );
    let payload = serde_json::json!({ "body": body });

    match github_request(reqwest::Method::POST, token, &url)
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            if !status.is_success() {
                let body_text = resp.text().await.unwrap_or_default();
                return Err(format!("GitHub API error {}: {}", status, body_text));
            }
            let v: serde_json::Value = match resp.json().await {
                Ok(v) => v,
                Err(e) => return Err(format!("Failed to parse GitHub response: {}", e)),
            };
            let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
            let html_url = v
                .get("html_url")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            Ok((id, html_url))
        }
        Err(e) => Err(format!("transport error: {}", e)),
    }
}

/// Post a comment on a GitHub issue.
pub async fn gh_issue_comment(db: &WardsonDbClient, repo: &str, number: u32, body: &str) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };
    let (repo, body) = (repo.trim(), body.trim());
    match post_github_comment(&token, repo, number, body).await {
        Ok((_id, html_url)) => format!("Comment posted on issue #{} in {}: {}", number, repo, html_url),
        Err(e) => format!("gh_issue_comment failed: {}", e),
    }
}

/// Post a comment on a GitHub pull request. Hits the same underlying endpoint
/// as `gh_issue_comment` — GitHub treats PR comments (the conversation tab) as
/// issue comments. Separate tool for semantic clarity in the catalog.
pub async fn gh_pr_comment(db: &WardsonDbClient, repo: &str, number: u32, body: &str) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };
    let (repo, body) = (repo.trim(), body.trim());
    match post_github_comment(&token, repo, number, body).await {
        Ok((_id, html_url)) => format!("Comment posted on PR #{} in {}: {}", number, repo, html_url),
        Err(e) => format!("gh_pr_comment failed: {}", e),
    }
}

/// Close a GitHub issue.
pub async fn gh_issue_close(db: &WardsonDbClient, repo: &str, number: u32) -> String {
    let change = StateChange { kind: "issues", new_state: "closed", tool_name: "gh_issue_close", artifact_label: "Issue", verb: "closed" };
    patch_issue_or_pr_state(db, repo, number, change).await
}

/// Reopen a previously-closed GitHub issue.
pub async fn gh_issue_reopen(db: &WardsonDbClient, repo: &str, number: u32) -> String {
    let change = StateChange { kind: "issues", new_state: "open", tool_name: "gh_issue_reopen", artifact_label: "Issue", verb: "reopened" };
    patch_issue_or_pr_state(db, repo, number, change).await
}

/// Close a GitHub pull request without merging.
pub async fn gh_pr_close(db: &WardsonDbClient, repo: &str, number: u32) -> String {
    let change = StateChange { kind: "pulls", new_state: "closed", tool_name: "gh_pr_close", artifact_label: "PR", verb: "closed" };
    patch_issue_or_pr_state(db, repo, number, change).await
}

/// One issue/PR state PATCH: `kind` is "issues" or "pulls" (URL path
/// segment), `new_state` is "open" or "closed", and the tool name, the
/// artifact label and the verb drive the error/success strings.
struct StateChange {
    kind: &'static str,
    new_state: &'static str,
    tool_name: &'static str,
    artifact_label: &'static str,
    verb: &'static str,
}

/// Shared implementation for issue/PR state PATCH operations.
async fn patch_issue_or_pr_state(db: &WardsonDbClient, repo: &str, number: u32, change: StateChange) -> String {
    let StateChange { kind, new_state, tool_name, artifact_label, verb } = change;
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };

    let repo = repo.trim();

    let url = format!("https://api.github.com/repos/{}/{}/{}", repo, kind, number);
    let payload = serde_json::json!({ "state": new_state });

    match github_request(reqwest::Method::PATCH, &token, &url)
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                return format!("{} failed: GitHub API {}: {}", tool_name, status, body);
            }
            let v: serde_json::Value = match resp.json().await {
                Ok(v) => v,
                Err(e) => return format!("Failed to parse GitHub response: {}", e),
            };
            let html_url = v.get("html_url").and_then(|x| x.as_str()).unwrap_or("");
            if html_url.is_empty() {
                format!("{} #{} {} in {}", artifact_label, number, verb, repo)
            } else {
                format!("{} #{} {}: {}", artifact_label, number, verb, html_url)
            }
        }
        Err(e) => format!("{} failed: transport error: {}", tool_name, e),
    }
}

/// Create a GitHub pull request.
pub async fn gh_pr_create(db: &WardsonDbClient, repo: &str, title: &str, head: &str, base: &str) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };

    let repo = repo.trim();
    let title = title.trim();
    let head = head.trim();
    let base = base.trim();

    let url = format!("https://api.github.com/repos/{}/pulls", repo);
    let payload = serde_json::json!({
        "title": title,
        "head": head,
        "base": base,
    });

    match github_request(reqwest::Method::POST, &token, &url)
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) => {
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return format!("GitHub API error {}: {}", status, body);
            }
            let pr: serde_json::Value = match resp.json().await {
                Ok(v) => v,
                Err(e) => return format!("Failed to parse GitHub response: {}", e),
            };
            let number = pr.get("number").and_then(|v| v.as_u64()).unwrap_or(0);
            let html_url = pr.get("html_url").and_then(|v| v.as_str()).unwrap_or("");
            format!("PR #{} created: {}\n{}", number, title, html_url)
        }
        Err(e) => format!("Failed to create PR: {}", e),
    }
}

/// Merge a GitHub pull request. Destructive-to-upstream: writes to shared
/// GitHub state under the operator's token scope — authorization is inherited,
/// not re-confirmed at call time (same model as gh_pr_create / gh_issue_close).
/// `method` is merge / squash / rebase, checked here as it always was.
pub async fn gh_pr_merge(db: &WardsonDbClient, repo: &str, number: u32, method: &str) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };

    let repo = repo.trim();
    let method = method.trim();
    if !matches!(method, "merge" | "squash" | "rebase") {
        return format!("gh_pr_merge rejected (invalid method '{}'; use merge, squash, or rebase)", method);
    }

    let url = format!(
        "https://api.github.com/repos/{}/pulls/{}/merge",
        repo, number
    );
    let payload = serde_json::json!({ "merge_method": method });

    match github_request(reqwest::Method::PUT, &token, &url)
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            match status.as_u16() {
                200 => {
                    let v: serde_json::Value = match resp.json().await {
                        Ok(v) => v,
                        Err(e) => return format!("Failed to parse GitHub response: {}", e),
                    };
                    let sha = v.get("sha").and_then(|x| x.as_str()).unwrap_or("");
                    let sha_short = if sha.len() >= 7 { &sha[..7] } else { sha };
                    let merged = v.get("merged").and_then(|x| x.as_bool()).unwrap_or(false);
                    if merged {
                        format!("PR #{} merged in {} (method: {}, sha: {})", number, repo, method, sha_short)
                    } else {
                        format!("PR #{} merge API returned 200 but merged=false; check the response", number)
                    }
                }
                405 => "gh_pr_merge rejected (PR not mergeable — check approvals, required status checks, or conflicts)".into(),
                409 => "gh_pr_merge rejected (merge conflict; resolve and retry)".into(),
                _ => {
                    let body = resp.text().await.unwrap_or_default();
                    format!("gh_pr_merge failed: GitHub API {}: {}", status, body)
                }
            }
        }
        Err(e) => format!("gh_pr_merge failed: transport error: {}", e),
    }
}

/// Outcome of a classic-projects fetch.
enum ProjectsFetch {
    Ok(Vec<serde_json::Value>),
    /// 404 on both user and org endpoints — owner has no classic projects.
    NotFound,
    /// 410 Gone — classic projects deprecated for this owner.
    Gone,
    /// Transport or other API error (non-404/410 status, or request failure).
    Err(String),
}

/// Fetch classic GitHub projects for `owner`, trying the user endpoint first
/// and falling back to the org endpoint on 404. Projects v2 is NOT supported;
/// this only talks to the classic REST API.
async fn fetch_classic_projects(token: &str, owner: &str) -> ProjectsFetch {
    let endpoints = [
        format!("https://api.github.com/users/{}/projects", owner),
        format!("https://api.github.com/orgs/{}/projects", owner),
    ];
    let mut last_status: Option<reqwest::StatusCode> = None;
    for url in &endpoints {
        match github_request(reqwest::Method::GET, token, url)
            .header("Accept", "application/vnd.github.inertia-preview+json")
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return match resp.json().await {
                        Ok(body) => ProjectsFetch::Ok(body),
                        Err(e) => ProjectsFetch::Err(format!("Failed to parse GitHub response: {}", e)),
                    };
                }
                if status.as_u16() == 404 {
                    last_status = Some(status);
                    continue; // try the other endpoint
                }
                if status.as_u16() == 410 {
                    return ProjectsFetch::Gone;
                }
                return ProjectsFetch::Err(format!("GitHub API error: {}", status));
            }
            Err(e) => return ProjectsFetch::Err(format!("Failed to fetch projects: {}", e)),
        }
    }
    if matches!(last_status.map(|s| s.as_u16()), Some(404)) {
        ProjectsFetch::NotFound
    } else {
        ProjectsFetch::Err(format!(
            "GitHub API error: {}",
            last_status.map(|s| s.to_string()).unwrap_or_else(|| "unknown".into())
        ))
    }
}

/// Shared 404/410 messages for classic-projects endpoints.
fn classic_projects_not_found_msg(owner: &str) -> String {
    format!(
        "No classic projects found for '{}'.\n\
         Note: this tool uses GitHub's classic Projects REST API. \
         Projects v2 (org-level boards) is not supported — use the GitHub web UI for those.",
        owner
    )
}

fn classic_projects_gone_msg(owner: &str) -> String {
    format!(
        "GitHub has deprecated classic projects for '{}' (410 Gone).\n\
         Use Projects v2 via the GitHub web UI (not yet supported by embraOS).",
        owner
    )
}

/// A line a project, by the number `gh_project_view` takes. A project has
/// an id as well, another figure: the list printed that one, and a number
/// read from the list found no project.
fn project_lines(projects: &[serde_json::Value]) -> String {
    let mut lines = String::new();
    for proj in projects {
        let number = proj.get("number").and_then(|v| v.as_u64()).unwrap_or(0);
        let name = proj.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let state = proj.get("state").and_then(|v| v.as_str()).unwrap_or("?");
        lines.push_str(&format!("  #{} {} ({})\n", number, name, state));
    }
    lines
}

/// The project of that number among an owner's.
fn project_numbered(projects: &[serde_json::Value], number: u64) -> Option<&serde_json::Value> {
    projects.iter().find(|p| p.get("number").and_then(|v| v.as_u64()) == Some(number))
}

/// List GitHub projects for a user or org (classic REST API).
pub async fn gh_project_list(db: &WardsonDbClient, owner: &str) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };

    let owner = owner.trim();
    match fetch_classic_projects(&token, owner).await {
        ProjectsFetch::Ok(projects) => {
            if projects.is_empty() {
                return format!("No projects found for {}.", owner);
            }
            format!("=== Projects: {} ({}) ===\n{}", owner, projects.len(), project_lines(&projects))
        }
        ProjectsFetch::NotFound => classic_projects_not_found_msg(owner),
        ProjectsFetch::Gone => classic_projects_gone_msg(owner),
        ProjectsFetch::Err(e) => e,
    }
}

/// View a specific GitHub classic project.
pub async fn gh_project_view(db: &WardsonDbClient, owner: &str, number: u32) -> String {
    let token = match resolve_github_token(db).await {
        Ok(Some(t)) => t,
        Ok(None) => return "GITHUB_TOKEN not set. Use /github-token <token> or set GITHUB_TOKEN env var.".into(),
        Err(why) => return why,
    };

    let owner = owner.trim();
    let target_num = u64::from(number);

    match fetch_classic_projects(&token, owner).await {
        ProjectsFetch::Ok(projects) => {
            if let Some(proj) = project_numbered(&projects, target_num) {
                serde_json::to_string_pretty(proj).unwrap_or_else(|_| "Failed to format project".into())
            } else {
                format!("Project #{} not found for {}", number, owner)
            }
        }
        ProjectsFetch::NotFound => classic_projects_not_found_msg(owner),
        ProjectsFetch::Gone => classic_projects_gone_msg(owner),
        ProjectsFetch::Err(e) => e,
    }
}

// -- GitHub tools -------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_issues",
    description = "List open GitHub issues for owner/repo (requires GITHUB_TOKEN)."
)]
pub struct GhIssuesArgs {
    /// owner/repo, e.g. `Ward-Software-Defined-Systems/embraOS`.
    pub repo: String,
}

impl GhIssuesArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_issues(ctx.db, &self.repo).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_issue_view",
    description = "Fetch a single GitHub issue by number. Returns title, body, author, state, labels, assignees, and the conversation thread's comments as JSON: all of them up to 200, of a longer thread the newest 101 to 200, with comments_left_out saying how many are missing. Use this before acting on an issue so the body and prior discussion are in context — the list view only carries the title."
)]
pub struct GhIssueViewArgs {
    /// owner/repo, e.g. `Ward-Software-Defined-Systems/embraOS`.
    pub repo: String,
    pub number: u32,
}

impl GhIssueViewArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_issue_view(ctx.db, &self.repo, self.number).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_prs",
    description = "List open GitHub pull requests for owner/repo (requires GITHUB_TOKEN)."
)]
pub struct GhPrsArgs {
    pub repo: String,
}

impl GhPrsArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_prs(ctx.db, &self.repo).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_pr_view",
    description = "Fetch a single GitHub pull request by number. Returns title, body, author, state, head/base refs, merge status (merged, mergeable, draft), labels, assignees, and the conversation thread's comments as JSON: all of them up to 200, of a longer thread the newest 101 to 200, with comments_left_out saying how many are missing. Symmetric with gh_issue_view — same core fields plus PR-specific merge metadata."
)]
pub struct GhPrViewArgs {
    /// owner/repo, e.g. `Ward-Software-Defined-Systems/embraOS`.
    pub repo: String,
    pub number: u32,
}

impl GhPrViewArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_pr_view(ctx.db, &self.repo, self.number).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_issue_create",
    is_side_effectful = true,
    description = "Create a GitHub issue in owner/repo."
)]
pub struct GhIssueCreateArgs {
    pub repo: String,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
}

impl GhIssueCreateArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_issue_create(ctx.db, &self.repo, &self.title, self.body.as_deref()).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_issue_close",
    is_side_effectful = true,
    description = "Close a GitHub issue by owner/repo and number."
)]
pub struct GhIssueCloseArgs {
    pub repo: String,
    pub number: u32,
}

impl GhIssueCloseArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_issue_close(ctx.db, &self.repo, self.number).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_issue_reopen",
    is_side_effectful = true,
    description = "Reopen a previously-closed GitHub issue."
)]
pub struct GhIssueReopenArgs {
    pub repo: String,
    pub number: u32,
}

impl GhIssueReopenArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_issue_reopen(ctx.db, &self.repo, self.number).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_issue_comment",
    is_side_effectful = true,
    description = "Post a comment on a GitHub issue."
)]
pub struct GhIssueCommentArgs {
    pub repo: String,
    pub number: u32,
    pub body: String,
}

impl GhIssueCommentArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_issue_comment(ctx.db, &self.repo, self.number, &self.body).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_pr_create",
    is_side_effectful = true,
    description = "Create a GitHub pull request. head is the source branch (e.g. \"feature-foo\"), base is the target (usually \"main\")."
)]
pub struct GhPrCreateArgs {
    pub repo: String,
    pub title: String,
    pub head: String,
    pub base: String,
}

impl GhPrCreateArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_pr_create(ctx.db, &self.repo, &self.title, &self.head, &self.base).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_pr_close",
    is_side_effectful = true,
    description = "Close a GitHub pull request without merging."
)]
pub struct GhPrCloseArgs {
    pub repo: String,
    pub number: u32,
}

impl GhPrCloseArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_pr_close(ctx.db, &self.repo, self.number).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_pr_comment",
    is_side_effectful = true,
    description = "Post a comment on a GitHub PR's conversation tab."
)]
pub struct GhPrCommentArgs {
    pub repo: String,
    pub number: u32,
    pub body: String,
}

impl GhPrCommentArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_pr_comment(ctx.db, &self.repo, self.number, &self.body).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PrMergeMethod {
    Merge,
    Squash,
    Rebase,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_pr_merge",
    is_side_effectful = true,
    description = "Merge a GitHub PR. Destructive to the upstream branch — writes to shared state. method defaults to \"merge\"; other options are \"squash\" and \"rebase\"."
)]
pub struct GhPrMergeArgs {
    pub repo: String,
    pub number: u32,
    #[serde(default = "default_pr_merge_method")]
    pub method: PrMergeMethod,
}

fn default_pr_merge_method() -> PrMergeMethod {
    PrMergeMethod::Merge
}

impl PrMergeMethod {
    /// The `merge_method` GitHub takes.
    fn as_str(&self) -> &'static str {
        match self {
            PrMergeMethod::Merge => "merge",
            PrMergeMethod::Squash => "squash",
            PrMergeMethod::Rebase => "rebase",
        }
    }
}

impl GhPrMergeArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_pr_merge(ctx.db, &self.repo, self.number, self.method.as_str()).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_project_list",
    description = "List GitHub projects for an owner (classic Projects API)."
)]
pub struct GhProjectListArgs {
    pub owner: String,
}

impl GhProjectListArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_project_list(ctx.db, &self.owner).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "gh_project_view",
    description = "View a specific GitHub project by owner and number."
)]
pub struct GhProjectViewArgs {
    pub owner: String,
    pub number: u32,
}

impl GhProjectViewArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(gh_project_view(ctx.db, &self.owner, self.number).await)
    }
}

#[cfg(test)]
mod native_args_tests {
    use super::*;

    /// A thread that could not be read is a sentence where the comments
    /// stand, and an empty list is a thread without any.
    #[test]
    fn a_comment_thread_that_could_not_be_read_is_no_empty_one() {
        let read = super::thread_comments(Ok(serde_json::json!([{"id": 7, "user": {"login": "keeper"}, "created_at": "2026-12-01T00:00:00Z", "body": "Not yet."}])));
        assert_eq!(read, serde_json::json!([{"id": 7, "author": "keeper", "created_at": "2026-12-01T00:00:00Z", "body": "Not yet."}]));
        assert_eq!(super::thread_comments(Ok(serde_json::json!([]))), serde_json::json!([]));
        for unread in [Err("GitHub API error 503".to_string()), Ok(serde_json::Value::Null)] {
            let shown = super::thread_comments(unread);
            assert!(shown.as_str().is_some_and(|said| said.contains("could not be read")), "{shown}");
        }
    }

    #[test]
    fn gh_issue_view_args_require_repo_and_number() {
        let a: GhIssueViewArgs = serde_json::from_value(serde_json::json!({
            "repo": "Ward-Software-Defined-Systems/Embra_Debug",
            "number": 52
        }))
        .unwrap();
        assert_eq!(a.repo, "Ward-Software-Defined-Systems/Embra_Debug");
        assert_eq!(a.number, 52);

        // Missing number → error; missing repo → error.
        assert!(
            serde_json::from_value::<GhIssueViewArgs>(serde_json::json!({"repo": "x/y"})).is_err()
        );
        assert!(
            serde_json::from_value::<GhIssueViewArgs>(serde_json::json!({"number": 1})).is_err()
        );
    }

    #[test]
    fn gh_pr_view_args_require_repo_and_number() {
        let a: GhPrViewArgs = serde_json::from_value(serde_json::json!({
            "repo": "Ward-Software-Defined-Systems/embraOS",
            "number": 1
        }))
        .unwrap();
        assert_eq!(a.repo, "Ward-Software-Defined-Systems/embraOS");
        assert_eq!(a.number, 1);

        assert!(
            serde_json::from_value::<GhPrViewArgs>(serde_json::json!({"repo": "x/y"})).is_err()
        );
    }

    #[test]
    fn gh_pr_merge_method_default_merge() {
        let a: GhPrMergeArgs = serde_json::from_value(serde_json::json!({
            "repo": "x/y", "number": 42
        }))
        .unwrap();
        assert!(matches!(a.method, PrMergeMethod::Merge));

        let b: GhPrMergeArgs = serde_json::from_value(serde_json::json!({
            "repo": "x/y", "number": 42, "method": "squash"
        }))
        .unwrap();
        assert!(matches!(b.method, PrMergeMethod::Squash));
    }
}

#[cfg(test)]
mod request_builder_tests {
    /// #37: every GitHub request is built by `github_request` — the one
    /// place a header, the client or the error shape changes.
    #[test]
    fn every_github_request_is_built_by_the_one_builder() {
        let src = include_str!("github.rs");
        let builder = src.find("fn github_request(").expect("the builder");
        let body_end = builder + src[builder..].find("\n}\n").expect("its end");
        let outside = format!("{}{}", &src[..builder], &src[body_end..]);
        assert!(!outside.contains("\"User-Agent\""), "a user agent set outside the builder");
        assert!(!outside.contains("\"Authorization\""), "a token set outside the builder");
        let (bare, fresh) = (["net::", "client()"].concat(), ["Client::", "new()"].concat());
        assert!(!outside.contains(&bare) && !outside.contains(&fresh), "a client built outside the builder");
    }
}

#[cfg(test)]
mod project_tests {
    use super::{project_lines, project_numbered};
    use serde_json::json;

    /// The list shows the number the view takes: it showed each project's
    /// id, by which the view finds none.
    #[test]
    fn a_project_is_listed_by_the_number_its_view_takes() {
        let projects = vec![
            json!({"id": 1002604, "number": 3, "name": "Roadmap", "state": "open"}),
            json!({"id": 1002699, "number": 7, "name": "Fixes", "state": "closed"}),
        ];
        assert_eq!(project_lines(&projects), "  #3 Roadmap (open)\n  #7 Fixes (closed)\n");
        assert_eq!(project_numbered(&projects, 3).map(|p| p["name"].clone()), Some(json!("Roadmap")));
        assert!(project_numbered(&projects, 1002604).is_none(), "an id is not a number");
        // A project without a number is listed as 0 and found by no number.
        let unnumbered = vec![json!({"id": 5, "name": "Old"})];
        assert_eq!(project_lines(&unnumbered), "  #0 Old (?)\n");
        assert!(project_numbered(&unnumbered, 0).is_none());
    }
}

#[cfg(test)]
mod list_tests {
    use super::*;

    /// The issue and pull-request lists ask for GitHub's largest page, and
    /// say when GitHub has more than it: they asked for ten and printed the
    /// page's length as the count, as the GitLab lists did (the swarm
    /// tracker's #19). GitHub sends no count of the whole list; its `Link`
    /// header names a next page when there is one.
    #[tokio::test]
    async fn a_list_asks_for_a_full_page_and_says_when_github_has_more() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        assert_eq!(list_url("o/r", "issues"), "https://api.github.com/repos/o/r/issues?state=open&per_page=100");
        assert_eq!(list_url("o/r", "pulls"), "https://api.github.com/repos/o/r/pulls?state=open&per_page=100");
        assert_eq!(list_header("Open Issues", "o/r", 100, true), "=== Open Issues: o/r (100 shown, the first page: GitHub has more) ===\n");
        assert_eq!(list_header("Open PRs", "o/r", 3, false), "=== Open PRs: o/r (3) ===\n");
        let next = r#"<https://api.github.com/repositories/1/issues?page=2>; rel="next", <https://api.github.com/repositories/1/issues?page=4>; rel="last""#;
        assert_eq!(pages_behind(Some(next)), Some(Behind::UpTo(4)));
        assert_eq!(pages_behind(Some(r#"<https://api.github.com/repositories/1/issues?per_page=100&page=2>; rel="next""#)), Some(Behind::Uncounted), "the last is not named");
        assert_eq!(pages_behind(Some(r#"<https://api.github.com/repositories/1/issues?page=1>; rel="prev", <https://api.github.com/repositories/1/issues?page=1>; rel="first""#)), None);
        assert!(pages_behind(None).is_none() && pages_behind(Some("")).is_none());

        let server = MockServer::start().await;
        let rows: Vec<serde_json::Value> = (1..=100).map(|number| serde_json::json!({"number": number, "title": format!("Issue {number}")})).collect();
        Mock::given(method("GET")).and(path("/repos/o/r/issues")).and(query_param("per_page", "100")).respond_with(ResponseTemplate::new(200).insert_header("link", next).set_body_json(&rows)).mount(&server).await;
        Mock::given(method("GET")).and(path("/repos/o/r/pulls")).respond_with(ResponseTemplate::new(200).set_body_json(&rows[..3])).mount(&server).await;
        let (page, more) = github_get_page("test-token", &format!("{}/repos/o/r/issues?state=open&per_page=100", server.uri()), "issues").await.unwrap();
        assert_eq!((page.as_array().map(Vec::len), more), (Some(100), true));
        let (page, more) = github_get_page("test-token", &format!("{}/repos/o/r/pulls?state=open&per_page=100", server.uri()), "PRs").await.unwrap();
        assert_eq!((page.as_array().map(Vec::len), more), (Some(3), false));
    }
}

#[cfg(test)]
mod thread_tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// GitHub lists a thread's oldest comments first. Of one with more pages
    /// than one the view showed the first hundred and said nothing of the
    /// newer ones, the last word among them.
    #[tokio::test]
    async fn a_long_threads_newest_comments_are_shown_and_the_rest_is_named() {
        let of = |from: u64, to: u64| (from..=to).map(|id| serde_json::json!({"id": id, "user": {"login": "keeper"}, "body": format!("word {id}")})).collect::<Vec<_>>();
        for (pages, last_id, shown, left_out) in [(1, 7, 1, None), (2, 130, 1, None), (4, 307, 201, Some("the oldest 200 comments are not shown"))] {
            let server = MockServer::start().await;
            let link = |page: u64| {
                let at = |n: u64, rel: &str| format!("<{}/comments?per_page=100&page={n}>; rel=\"{rel}\"", server.uri());
                if page < pages { [at(page + 1, "next"), at(pages, "last")].join(", ") } else { at(1, "first") }
            };
            for page in 1..=pages {
                let answer = ResponseTemplate::new(200).insert_header("link", link(page).as_str()).set_body_json(of(100 * (page - 1) + 1, last_id.min(100 * page)));
                Mock::given(method("GET")).and(path("/comments")).and(query_param("page", page.to_string())).respond_with(answer).mount(&server).await;
            }
            let thread = thread_at("test-token", &format!("{}/comments", server.uri())).await;
            assert_eq!(thread.left_out.as_deref(), left_out, "{pages}");
            let ids: Vec<u64> = thread.comments.as_array().unwrap().iter().map(|comment| comment["id"].as_u64().unwrap()).collect();
            assert_eq!(ids, (shown..=last_id).collect::<Vec<_>>(), "{pages} pages");
            let view = thread.in_view(serde_json::json!({"number": 1}));
            assert_eq!(view["comments_left_out"].as_str(), left_out);
        }
        // A later page that could not be read leaves no thread that reads as whole, and what was read is shown.
        const FAILED: &str = "GitHub API error: 502 Bad Gateway";
        for (last, unread, shown, left_out) in [
            (2, vec![2], (1, 100), format!("the newest comments, behind these, could not be read: {FAILED}")),
            (4, vec![4], (201, 300), format!("the oldest 200 comments are not shown; the newest comments, behind these, could not be read: {FAILED}")),
            (4, vec![3], (301, 400), format!("the oldest 200 comments are not shown; 100 comments before these could not be read: {FAILED}")),
            (4, vec![3, 4], (1, 100), format!("only the oldest 100 comments are shown: the newer ones could not be read: {FAILED}")),
            // GitHub counted no pages.
            (0, vec![], (1, 100), "only the oldest 100 comments are shown: there are newer ones, and GitHub did not say how many".to_string()),
        ] {
            let server = MockServer::start().await;
            let mut link = format!("<{}/comments?page=2>; rel=\"next\"", server.uri());
            if last > 0 {
                link.push_str(&format!(", <{}/comments?page={last}>; rel=\"last\"", server.uri()));
            }
            for page in 1..=last.max(1) {
                let answer = match unread.contains(&page) {
                    true => ResponseTemplate::new(502),
                    false => ResponseTemplate::new(200).insert_header("link", link.as_str()).set_body_json(of(100 * (page - 1) + 1, 100 * page)),
                };
                Mock::given(query_param("page", page.to_string())).respond_with(answer).mount(&server).await;
            }
            let thread = thread_at("test-token", &format!("{}/comments", server.uri())).await;
            let ids: Vec<u64> = thread.comments.as_array().unwrap().iter().map(|comment| comment["id"].as_u64().unwrap()).collect();
            assert_eq!((ids[0], ids[ids.len() - 1], ids.len()), (shown.0, shown.1, 100), "{last} {unread:?}");
            assert_eq!(thread.left_out, Some(left_out), "{last} {unread:?}");
        }
    }
}

#[cfg(test)]
mod issue_list_tests {
    use super::issue_list_text;
    use serde_json::json;

    /// GitHub's issues endpoint lists the open pull requests among the
    /// issues: `gh_issues` leaves them out and says how many it left.
    #[test]
    fn an_issue_page_leaves_the_pull_requests_out_and_counts_them() {
        let page = [
            json!({"number": 12, "title": "The cache misses", "labels": [{"name": "bug"}]}),
            json!({"number": 13, "title": "Bump the lock", "pull_request": {"url": "https://api.github.com/repos/o/r/pulls/13"}}),
            json!({"number": 14, "title": "A second issue"}),
        ];
        assert_eq!(
            issue_list_text("o/r", &page, false),
            "=== Open Issues: o/r (2) ===\n  (1 pull request on the page left out: gh_prs lists them)\n  #12 The cache misses [bug]\n  #14 A second issue\n"
        );
        assert_eq!(issue_list_text("o/r", &page[..1], true), "=== Open Issues: o/r (1 shown, the first page: GitHub has more) ===\n  #12 The cache misses [bug]\n");
        let pulls = [page[1].clone(), page[1].clone()];
        assert_eq!(issue_list_text("o/r", &pulls, false), "No open issues for o/r.\n  (2 pull requests on the page left out: gh_prs lists them)");
        assert_eq!(issue_list_text("o/r", &pulls, true), "No open issues on the first page for o/r: GitHub has more.\n  (2 pull requests on the page left out: gh_prs lists them)\n");
        assert_eq!(issue_list_text("o/r", &[], false), "No open issues for o/r.");
    }
}
