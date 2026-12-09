//! Built-in tools and the smart layer's hooks.

pub mod agent_files;
pub mod agents;
pub mod bash;
pub mod diff;
pub mod fleet;
pub mod format;
pub mod fs_tools;
pub mod fuzzy;
pub mod images;
pub mod locate;
pub mod mcp;
pub mod lsp;
pub mod mode;
pub mod patch;
pub mod profile;
pub mod replace;
pub mod reverse;
mod reverse_bash;
pub mod reverse_inspect;
pub mod reverse_pack;
pub mod schedule;
pub mod search;
pub mod skills;
pub mod survey;
pub mod terminals;
pub mod web;
pub mod smart;

use bp_core::hooks::Hooks;
use bp_core::ToolRegistry;
use std::path::PathBuf;
use std::sync::Arc;

pub struct Builtins {
    pub tools: ToolRegistry,
    pub hooks: Vec<Arc<dyn Hooks>>,
    pub modes: Arc<mode::Modes>,
    pub reverse: Arc<reverse::ReverseController>,
    pub todos: Arc<agents::Todos>,
    pub seen: Arc<fs_tools::Seen>,
    pub locks: Arc<fs_tools::FileLocks>,
}

pub struct BuiltinOptions {
    pub tmp_dir: PathBuf,
    pub truncate_dir: PathBuf,
    pub max_steps: u32,
    pub doom_loop_threshold: usize,
    pub diagnostics: Option<Arc<dyn fs_tools::Diagnostics>>,
    /// Formats files after write and edit when set.
    pub formatter: Option<Arc<format::Formatter>>,
    /// `apply_patch` (GPT models, as Codex) in place of `edit` and `write`.
    pub apply_patch: bool,
    /// Offers `web_search`, asked of this model.
    pub web_search: Option<bp_llm::Model>,
    /// Instruction files already in the system prompt.
    pub instruction_files: Vec<PathBuf>,
    pub cwd: PathBuf,
    /// `[profile]` overrides for the check and test commands.
    pub check_command: Option<String>,
    pub test_command: Option<String>,
    /// Offers `task` and `task_result` when set.
    pub subagents: Option<Arc<dyn agents::Subagents>>,
    /// Skills on offer: the `skill` tool loads them.
    pub skills: Arc<Vec<skills::Skill>>,
    /// Where background agents are tracked (the UI shows it too).
    pub fleet: Option<Arc<fleet::Fleet>>,
    /// Offers `question` when a UI is attached.
    pub questions: Option<Arc<agents::Questions>>,
    /// The session's Reverse Mode, shared with its subagents so the gate
    /// holds for them too.
    pub reverse: Arc<reverse::ReverseController>,
}

/// The default tool set (OpenCode's, minus what bp does not have yet) and
/// the hooks that make the loop behave like OpenCode's.
pub fn builtins(o: BuiltinOptions) -> Builtins {
    let seen = Arc::new(fs_tools::Seen::default());
    seen.files.lock().unwrap().extend(o.instruction_files);
    let locks = Arc::new(fs_tools::FileLocks::default());
    let mut tools = ToolRegistry::new();
    tools.add(Arc::new(fs_tools::ReadTool { seen: seen.clone() }));
    if o.apply_patch {
        tools.add(Arc::new(patch::ApplyPatchTool { locks: locks.clone(), diagnostics: o.diagnostics, formatter: o.formatter }));
    } else {
        tools.add(Arc::new(fs_tools::WriteTool { locks: locks.clone(), diagnostics: o.diagnostics.clone(), formatter: o.formatter.clone() }));
        tools.add(Arc::new(fs_tools::EditTool { locks: locks.clone(), diagnostics: o.diagnostics, formatter: o.formatter }));
    }
    let bash = bash::BashTool::new(o.tmp_dir);
    let shell = bash.shell.clone();
    tools.add(Arc::new(bash));
    tools.add(Arc::new(terminals::BashOutputTool));
    tools.add(Arc::new(terminals::KillShellTool));
    tools.add(Arc::new(profile::CheckTool { testing: false, shell: shell.clone(), overrides: o.check_command }));
    tools.add(Arc::new(profile::CheckTool { testing: true, shell, overrides: o.test_command }));
    let web_client = reqwest::Client::builder().user_agent(concat!("bp/", env!("CARGO_PKG_VERSION"))).build().unwrap_or_default();
    // The search model reads fetched pages too (a cheap one when picked).
    tools.add(Arc::new(web::WebFetchTool::new(o.web_search.clone(), web_client.clone())));
    if let Some(model) = o.web_search {
        tools.add(Arc::new(web::WebSearchTool { model, client: web_client }));
    }
    tools.add(Arc::new(search::GrepTool));
    tools.add(Arc::new(search::GlobTool));
    tools.add(Arc::new(search::FindFileTool));
    if std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("zoxide").is_file())) {
        tools.add(Arc::new(locate::LocateProject));
    }
    tools.add_hidden(Arc::new(smart::InvalidTool));
    let todos = Arc::new(agents::Todos::default());
    tools.add(Arc::new(agents::TodoTool { todos: todos.clone() }));
    if let Some(s) = o.subagents {
        let fleet = o.fleet.unwrap_or_default();
        tools.add(Arc::new(agents::TaskTool { agents: s, fleet: fleet.clone() }));
        tools.add(Arc::new(agents::TaskResultTool { fleet }));
    }
    if !o.skills.is_empty() {
        tools.add(Arc::new(skills::SkillTool { skills: o.skills.clone() }));
    }
    tools.add(Arc::new(schedule::ScheduleTool));
    tools.add(Arc::new(schedule::ScheduleListTool));
    tools.add(Arc::new(schedule::ScheduleCancelTool));
    if let Some(q) = o.questions {
        tools.add(Arc::new(agents::QuestionTool { bridge: q }));
    }
    let has_task = tools.contains("task");
    smart::sweep_truncations(&o.truncate_dir);
    let modes = Arc::new(mode::Modes::default());
    let reverse_ctrl = o.reverse;
    let reverse_tool = Arc::new(reverse::ReverseTool { controller: reverse_ctrl.clone() });
    let reverse_spec = reverse_tool.spec();
    tools.add_hidden(reverse_tool);
    let hooks: Vec<Arc<dyn Hooks>> = vec![
        Arc::new(images::FrozenImages { dir: bp_core::config::state_dir().join("images") }),
        Arc::new(mode::ModeHooks { modes: modes.clone(), cwd: o.cwd }),
        Arc::new(reverse::ReverseHook { controller: reverse_ctrl.clone(), tool_spec: reverse_spec }),
        Arc::new(smart::Truncation { dir: o.truncate_dir, has_task_tool: has_task }),
        Arc::new(smart::DoomLoop::new(o.doom_loop_threshold)),
        Arc::new(smart::Repair),
        Arc::new(smart::MaxSteps { max: o.max_steps }),
        Arc::new(smart::Trace),
    ];
    Builtins { tools, hooks, modes, reverse: reverse_ctrl, todos, seen, locks }
}
