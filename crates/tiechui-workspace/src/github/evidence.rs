use serde::{Deserialize, Serialize};
use tiechui_protocol::workspace::PullRequestAction;
use tree_sitter::{Node, Parser};

use super::{PullRequestId, repository};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Created(PullRequestId),
    Pushed {
        repo: String,
        branch: String,
        sha: String,
    },
}

impl Change {
    pub fn action(&self) -> PullRequestAction {
        match self {
            Self::Created(_) => PullRequestAction::Created,
            Self::Pushed { .. } => PullRequestAction::Pushed,
        }
    }
}

#[derive(Default)]
struct Commands {
    creates: Vec<Option<String>>,
    push: bool,
}

pub fn changes(script: &str, output: &str) -> Vec<Change> {
    let mut commands = Commands::default();
    if commands.inspect(script, 0).is_none() {
        return Vec::new();
    }
    let ids: Vec<_> = output
        .lines()
        .filter_map(|line| PullRequestId::from_url(line.trim()))
        .collect();
    let mut changes = Vec::new();
    if ids.len() == commands.creates.len()
        && ids
            .iter()
            .zip(&commands.creates)
            .all(|(id, repo)| repo.as_ref().is_none_or(|expected| *expected == id.repo))
    {
        changes.extend(ids.into_iter().map(Change::Created));
    }
    if commands.push {
        changes.extend(pushed_refs(output));
    }
    changes
}

impl Commands {
    fn inspect(&mut self, script: &str, depth: usize) -> Option<()> {
        if depth > 3 {
            return None;
        }
        let tree = parse_bash_tree(script)?;
        let mut nodes = vec![tree.root_node()];
        while let Some(node) = nodes.pop() {
            match node.kind() {
                "program" | "list" | "redirected_statement" => {
                    let start = nodes.len();
                    nodes.extend(node.children(&mut node.walk()));
                    nodes[start..].reverse();
                }
                "command" => self.command(node, script, depth)?,
                "comment" | "&&" | ";" | "file_redirect" | "heredoc_redirect" => {}
                _ => return None,
            }
        }
        Some(())
    }

    fn command(&mut self, node: Node<'_>, script: &str, depth: usize) -> Option<()> {
        let words: Vec<_> = node
            .named_children(&mut node.walk())
            .filter(|child| child.kind() != "variable_assignment")
            .map(|word| &script[word.byte_range()])
            .collect();
        let (program, args) = invocation(&words)?;
        match (program, args) {
            ("cd", [_]) => Some(()),
            ("bash" | "sh" | "zsh", ["-lc" | "-c", body]) => self.inspect(unquote(body), depth + 1),
            ("gh", args) => {
                self.creates.push(create_repo(args)?);
                Some(())
            }
            ("git", args) => self.git(args),
            _ => None,
        }
    }

    fn git(&mut self, mut args: &[&str]) -> Option<()> {
        while let ["-C" | "-c", _, tail @ ..] = args {
            args = tail;
        }
        match args {
            ["add" | "commit", ..] => Some(()),
            ["push", flags @ ..] if !flags.iter().any(|flag| excludes_push(unquote(flag))) => {
                self.push = true;
                Some(())
            }
            _ => None,
        }
    }
}

fn excludes_push(flag: &str) -> bool {
    matches!(flag, "--dry-run" | "--delete" | "--tags")
        || (flag.starts_with('-') && !flag.starts_with("--") && flag.contains(['n', 'd']))
}

fn parse_bash_tree(script: &str) -> Option<tree_sitter::Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(script, None)?;
    (!tree.root_node().has_error()).then_some(tree)
}

fn strip_env_assignments<'a>(mut words: &'a [&'a str]) -> &'a [&'a str] {
    while let [assignment, tail @ ..] = words
        && assignment.contains('=')
    {
        words = tail;
    }
    words
}

fn invocation<'a>(mut words: &'a [&'a str]) -> Option<(&'a str, &'a [&'a str])> {
    loop {
        let (head, args) = words.split_first()?;
        match unquote(head).rsplit('/').next()? {
            "env" => words = strip_env_assignments(args),
            "command" | "time" | "nohup" => words = args,
            "timeout" => words = args.get(1..)?,
            program => return Some((program, args)),
        }
    }
}

fn unquote(word: &str) -> &str {
    word.strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| word.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .unwrap_or(word)
}

fn create_repo(args: &[&str]) -> Option<Option<String>> {
    let mut repo = None;
    let mut words = args.iter().map(|word| unquote(word));
    let mut positional = Vec::new();
    while let Some(word) = words.next() {
        consume_create_arg(word, &mut words, &mut repo, &mut positional)?;
    }
    (positional == ["pr", "create"]).then_some(repo)
}

fn consume_create_arg<'a>(
    word: &'a str,
    words: &mut impl Iterator<Item = &'a str>,
    repo: &mut Option<String>,
    positional: &mut Vec<&'a str>,
) -> Option<()> {
    if matches!(word, "--dry-run" | "--help" | "-h") {
        return None;
    }
    if let Some(arg) = match word {
        "--repo" | "-R" => Some(words.next()?),
        _ => word.strip_prefix("--repo="),
    } {
        *repo = Some(repository(arg)?);
    } else if positional.len() < 2 {
        positional.push(word);
    }
    Some(())
}

fn pushed_refs(output: &str) -> Vec<Change> {
    let mut changes = Vec::new();
    let mut repo = None;
    for line in output.lines() {
        if let Some(to) = line.strip_prefix("To ") {
            repo = [
                "https://github.com/",
                "git@github.com:",
                "github.com:",
                "ssh://git@github.com/",
            ]
            .into_iter()
            .find_map(|prefix| to.trim().strip_prefix(prefix))
            .and_then(|slug| repository(slug.strip_suffix(".git").unwrap_or(slug)));
        } else if let Some(repo) = &repo
            && let Some((sha, branch)) = branch_update(line)
        {
            changes.push(Change::Pushed {
                repo: repo.clone(),
                branch,
                sha,
            });
        }
    }
    changes
}

fn parse_push_ref_fields<'a>(fields: &[&'a str]) -> Option<(&'a str, &'a str)> {
    match fields {
        [range, _, "->", branch] | ["+", range, _, "->", branch, "(forced", "update)"] => {
            Some((*range, *branch))
        }
        [refs, range] | ["+", refs, range, "(forced", "update)"] => {
            Some((*range, refs.split_once(":refs/heads/")?.1))
        }
        _ => None,
    }
}

fn is_valid_branch_name(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with(['-', '+'])
        && !branch.starts_with("refs/")
        && !branch.contains("..")
}

fn branch_update(line: &str) -> Option<(String, String)> {
    let fields: Vec<_> = line.split_whitespace().collect();
    let (range, branch) = parse_push_ref_fields(&fields)?;
    let (before, after) = range.split_once("...").or_else(|| range.split_once(".."))?;
    if ![before, after]
        .into_iter()
        .all(|sha| (4..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    if !is_valid_branch_name(branch) {
        return None;
    }
    Some((after.to_ascii_lowercase(), branch.to_owned()))
}
