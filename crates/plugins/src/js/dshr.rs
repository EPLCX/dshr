//! `host.dshr`：受控地读写宿主自己的数据——程序设置、Skills、全部会话、MCP 服务器。
//!
//! 每一组都有自己的能力（`dshr:config:read` / `dshr:config:write`、`dshr:skills`、`dshr:sessions:read` /
//! `dshr:sessions:write`、`dshr:mcp`）。改东西的操作还要这次调用允许“替用户做事”（工具没标 `readOnly`、
//! 页面动作、异步钩子），工具按“交给外部”把关。API Key 在系统钥匙串里，这里碰不到。
//! 实现都复用现有的函数：`dshr_config::Config`、`dshr_agent` 的会话目录函数、`dshr_core::SessionLog`。

use std::path::{Path, PathBuf};

use dshr_config::{Config, Paths};
use dshr_core::{EventBody, SessionLog};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::manifest::Capabilities;

/// 一次最多读出的会话事件、导入的事件。
const MAX_EVENTS: usize = 2000;
const MAX_SKILL_BYTES: usize = 256 * 1024;

pub(super) struct Dshr<'a> {
    pub capabilities: &'a Capabilities,
    /// 数据目录（`~/.dshr`）。
    pub home: &'a Path,
    /// 这次调用能不能改东西。
    pub may_act: bool,
    pub plugin: &'a str,
}

impl Dshr<'_> {
    fn paths(&self) -> Paths {
        Paths { home: self.home.to_owned() }
    }

    fn need_act(&self) -> Result<(), String> {
        if self.may_act {
            Ok(())
        } else {
            Err("changing the app's data is only available to tools that are not declared readOnly, page actions and async hooks".into())
        }
    }

    /// `method` 是 `config.get` 这样的名字，`args` 是 JSON 数组。返回 JSON 文本。
    ///
    /// 方法都在 [`METHODS`] 里登记：能力检查、“替用户做事”的检查、日志和通知主程序重新读设置都在这里统一做，
    /// 每个方法只写自己的那段逻辑。
    pub fn call(&self, method: &str, args: &str) -> Result<String, String> {
        let entry = METHODS.iter().find(|entry| entry.name == method).ok_or_else(|| format!("unknown host.dshr method {method}"))?;
        let values: Vec<Value> = serde_json::from_str(args).map_err(|error| format!("invalid arguments: {error}"))?;
        if !entry.capabilities.iter().any(|name| self.capabilities.flag(name) == Some(true)) {
            return Err(format!("this plugin does not declare the `{}` capability in plugin.toml", entry.capabilities[0]));
        }
        if entry.mutates {
            self.need_act()?;
        }
        let result = (entry.run)(self, &Args { method, values })?;
        if entry.mutates {
            tracing::info!(plugin = self.plugin, method, "插件改了宿主的数据");
        }
        // 改了配置文件：告诉主程序重新读（MCP 服务器的增删即时生效）。
        if entry.config_changed
            && let Some(changed) = crate::app::app_services().config_changed
        {
            changed();
        }
        Ok(result.to_string())
    }

    fn load_config(&self) -> Result<Config, String> {
        Config::load(&self.paths()).map_err(|error| format!("cannot read the settings: {error}"))
    }

    /// 读设置、改、写回。
    fn edit_config(&self, edit: impl FnOnce(&mut Config)) -> Result<Value, String> {
        let mut config = self.load_config()?;
        edit(&mut config);
        config.save(&self.paths()).map_err(|error| error.to_string())?;
        Ok(Value::Null)
    }

    /// 把 `patch`（JSON 对象）合并进现在的设置，检查合并结果还是合法的设置，再写回 `config.toml`。
    fn patch_config(&self, patch: Value) -> Result<Value, String> {
        if !patch.is_object() {
            return Err("config.patch expects an object".into());
        }
        let mut current = serde_json::to_value(self.load_config()?).map_err(|error| error.to_string())?;
        merge(&mut current, patch);
        let config: Config = serde_json::from_value(current).map_err(|error| format!("the patched settings are not valid: {error}"))?;
        config.save(&self.paths()).map_err(|error| format!("cannot save the settings: {error}"))?;
        serde_json::to_value(config).map_err(|error| error.to_string())
    }

    fn skills_dir(&self) -> PathBuf {
        self.home.join("skills")
    }

    /// `skills/<名字>/SKILL.md`；名字只能是小写字母、数字、`-`、`_`。
    fn skill_file(&self, name: &str) -> Result<PathBuf, String> {
        if !crate::manifest::valid_id(name) {
            return Err(format!("invalid skill name {name}: use lowercase letters, digits, `-` and `_`"));
        }
        Ok(self.skills_dir().join(name).join("SKILL.md"))
    }

    fn list_skills(&self) -> Value {
        let Ok(entries) = std::fs::read_dir(self.skills_dir()) else { return json!([]) };
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.path().join("SKILL.md").is_file())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        Value::Array(names.into_iter().map(Value::String).collect())
    }

    fn list_sessions(&self) -> Value {
        let sessions = dshr_agent::list_sessions_cached(&self.paths().sessions_dir());
        Value::Array(
            sessions
                .into_iter()
                .map(|session| {
                    let modified = session
                        .modified
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|since| since.as_millis() as u64);
                    json!({
                        "id": session.id,
                        "title": session.title,
                        "modified": modified,
                        "workspace": session.workspace.map(|path| path.display().to_string()),
                    })
                })
                .collect(),
        )
    }

    fn read_session(&self, id: &str, last: usize) -> Result<Value, String> {
        if !crate::manifest::valid_session_id(id) {
            return Err(format!("invalid session id {id}"));
        }
        let path = dshr_agent::session_log_path(&self.paths().sessions_dir(), id);
        // 从文件末尾往前一行行读，凑够 `last` 条就停：长会话里只读、只解析用得着的那一截，
        // 不再把整份日志解析一遍、再把每条事件都转成 JSON 值。解析不了的行（没写完的最后一行、坏行）跳过。
        let failed = |error: std::io::Error| format!("cannot read session {id}: {error}");
        let mut lines = super::host::ReverseLines::open(&path).map_err(failed)?;
        let mut events = Vec::new();
        while events.len() < last {
            let Some(line) = lines.next_line().map_err(failed)? else { break };
            if let Ok(dshr_core::LogEntry::Known(event)) = dshr_core::LogEntry::parse(&line)
                && let Ok(value) = serde_json::to_value(&event)
            {
                events.push(value);
            }
        }
        events.reverse();
        Ok(Value::Array(events))
    }

    /// `{ title, workspace, events: [{ type, data }] }` → 一个新会话，返回它的 id。只接受普通的对话事件。
    fn import_session(&self, input: Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        struct Import {
            title: Option<String>,
            workspace: Option<String>,
            events: Vec<Value>,
        }
        let import: Import = serde_json::from_value(input).map_err(|error| format!("invalid import: {error}"))?;
        if import.events.len() > MAX_EVENTS * 10 {
            return Err("too many events to import".into());
        }
        let mut bodies = Vec::new();
        if let Some(workspace) = import.workspace {
            bodies.push(EventBody::SessionWorkspace { path: workspace });
        }
        if let Some(title) = import.title {
            bodies.push(EventBody::SessionTitle { title });
        }
        for (index, event) in import.events.into_iter().enumerate() {
            let body: EventBody = serde_json::from_value(event).map_err(|error| format!("event {index} is not a valid event: {error}"))?;
            bodies.push(body);
        }
        let id = new_session_id();
        let paths = self.paths();
        let mut log = SessionLog::create(paths.session_log(&id)).map_err(|error| format!("cannot create the session: {error}"))?;
        log.append_all(bodies).map_err(|error| format!("cannot write the session: {error}"))?;
        Ok(Value::String(id))
    }
}

/// 一个 `host.dshr` 方法的参数（脚本传来的 JSON 数组）。
pub(super) struct Args<'a> {
    method: &'a str,
    values: Vec<Value>,
}

impl Args<'_> {
    /// 第 `index` 个参数；没给时是 `null`。
    fn arg(&self, index: usize) -> Value {
        self.values.get(index).cloned().unwrap_or(Value::Null)
    }

    fn text(&self, index: usize) -> Result<String, String> {
        self.values
            .get(index)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("{}: argument {} must be a string", self.method, index + 1))
    }

    fn session_id(&self, index: usize) -> Result<String, String> {
        let id = self.text(index)?;
        if crate::manifest::valid_session_id(&id) { Ok(id) } else { Err(format!("invalid session id {id}")) }
    }
}

type Run = fn(&Dshr<'_>, &Args<'_>) -> Result<Value, String>;

/// `host.dshr` 上的一个方法。
///
/// 加一个方法只要在 [`METHODS`] 里加一项：脚本里的 `host.dshr.<组>.<名字>` 由 `prelude.js` 按这张表自动生成，
/// 能力、代办检查、日志、重新读设置都由 [`Dshr::call`] 统一处理。用到的能力必须是清单认识的不带参数的能力
/// （`manifest.rs` 的 `FLAGS`）；新能力要在那里登记，并在设置页给出说明（`ui/src/permissions.rs`）。
pub(super) struct HostMethod {
    /// `组.名字`，如 `skills.list`。
    pub name: &'static str,
    /// 声明了其中任一能力就能调用（写能力通常也能读）。报错时提示第一个。
    pub capabilities: &'static [&'static str],
    /// 改宿主的数据：只在可以代办的场合可用，调用后记日志。
    pub mutates: bool,
    /// 改了 `config.toml`：调用后通知主程序重新读。
    pub config_changed: bool,
    run: Run,
}

const fn read(name: &'static str, capabilities: &'static [&'static str], run: Run) -> HostMethod {
    HostMethod { name, capabilities, mutates: false, config_changed: false, run }
}

const fn write(name: &'static str, capabilities: &'static [&'static str], run: Run) -> HostMethod {
    HostMethod { name, capabilities, mutates: true, config_changed: false, run }
}

/// 改设置文件的方法。
const fn write_config(name: &'static str, capabilities: &'static [&'static str], run: Run) -> HostMethod {
    HostMethod { name, capabilities, mutates: true, config_changed: true, run }
}

const CONFIG_READ: &[&str] = &["dshr:config:read", "dshr:config:write"];
const CONFIG_WRITE: &[&str] = &["dshr:config:write"];
const SKILLS: &[&str] = &["dshr:skills"];
const SESSIONS_READ: &[&str] = &["dshr:sessions:read", "dshr:sessions:write"];
const SESSIONS_WRITE: &[&str] = &["dshr:sessions:write"];
const MCP: &[&str] = &["dshr:mcp"];

pub(super) const METHODS: &[HostMethod] = &[
    read("config.get", CONFIG_READ, |dshr, _| serde_json::to_value(dshr.load_config()?).map_err(|error| error.to_string())),
    write_config("config.patch", CONFIG_WRITE, |dshr, args| dshr.patch_config(args.arg(0))),
    read("skills.list", SKILLS, |dshr, _| Ok(dshr.list_skills())),
    read("skills.read", SKILLS, |dshr, args| {
        let path = dshr.skill_file(&args.text(0)?)?;
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Value::String(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
            Err(error) => Err(format!("cannot read the skill: {error}")),
        }
    }),
    write("skills.write", SKILLS, |dshr, args| {
        let (path, content) = (dshr.skill_file(&args.text(0)?)?, args.text(1)?);
        if content.len() > MAX_SKILL_BYTES {
            return Err(format!("the skill is too large (the limit is {MAX_SKILL_BYTES} bytes)"));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&path, content).map_err(|error| format!("cannot write the skill: {error}"))?;
        Ok(Value::Null)
    }),
    write("skills.remove", SKILLS, |dshr, args| {
        let dir = dshr.skill_file(&args.text(0)?)?.parent().map(Path::to_owned).unwrap_or_default();
        match std::fs::remove_dir_all(&dir) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
            _ => Ok(Value::Null),
        }
    }),
    read("sessions.list", SESSIONS_READ, |dshr, _| Ok(dshr.list_sessions())),
    read("sessions.read", SESSIONS_READ, |dshr, args| {
        let last = args.arg(1).get("last").and_then(Value::as_u64).map_or(MAX_EVENTS, |last| last as usize).min(MAX_EVENTS);
        dshr.read_session(&args.session_id(0)?, last)
    }),
    write("sessions.rename", SESSIONS_WRITE, |dshr, args| {
        dshr_agent::rename_session(&dshr.paths().sessions_dir(), &args.session_id(0)?, &args.text(1)?)
            .map_err(|error| error.to_string())?;
        Ok(Value::Null)
    }),
    write("sessions.remove", SESSIONS_WRITE, |dshr, args| {
        dshr_agent::delete_session(&dshr.paths().sessions_dir(), &args.session_id(0)?).map_err(|error| error.to_string())?;
        Ok(Value::Null)
    }),
    write("sessions.fork", SESSIONS_WRITE, |dshr, args| {
        let turn = args.arg(1).as_u64().ok_or("sessions.fork: the turn must be a number")? as u32;
        let id = new_session_id();
        dshr_agent::fork_session(&dshr.paths().sessions_dir(), &args.session_id(0)?, turn, &id).map_err(|error| error.to_string())?;
        Ok(Value::String(id))
    }),
    write("sessions.import", SESSIONS_WRITE, |dshr, args| dshr.import_session(args.arg(0))),
    read("mcp.list", MCP, |dshr, _| {
        let servers = dshr.load_config()?.mcp_servers();
        Ok(Value::Array(
            servers
                .into_iter()
                .map(|server| json!({ "name": server.name, "command": server.command_line, "enabled": server.enabled }))
                .collect(),
        ))
    }),
    write_config("mcp.add", MCP, |dshr, args| {
        let server = args.arg(1);
        let command = server.get("command").and_then(Value::as_str).ok_or("mcp.add: `command` is required")?;
        let list: Vec<String> = server
            .get("args")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        let name = args.text(0)?;
        dshr.edit_config(|config| config.add_mcp_server(&name, command, list))
    }),
    write_config("mcp.remove", MCP, |dshr, args| {
        let name = args.text(0)?;
        dshr.edit_config(|config| config.remove_mcp_server(&name))
    }),
    write_config("mcp.setEnabled", MCP, |dshr, args| {
        let (name, enabled) = (args.text(0)?, args.arg(1).as_bool().unwrap_or(true));
        dshr.edit_config(|config| config.set_mcp_server_enabled(&name, enabled))
    }),
];

/// 全部方法名，JSON 数组：`prelude.js` 据此生成 `host.dshr`。
pub(super) fn method_names() -> String {
    Value::Array(METHODS.iter().map(|entry| Value::String(entry.name.to_owned())).collect()).to_string()
}

/// JSON 合并：对象逐键合并，其余直接替换；`null` 删掉这一项。
fn merge(target: &mut Value, patch: Value) {
    match (target, patch) {
        (Value::Object(target), Value::Object(patch)) => {
            for (key, value) in patch {
                if value.is_null() {
                    target.remove(&key);
                } else {
                    merge(target.entry(key).or_insert(Value::Null), value);
                }
            }
        }
        (target, patch) => *target = patch,
    }
}

fn new_session_id() -> String {
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let mut bytes = [0u8; 4];
    let _ = getrandom::fill(&mut bytes);
    format!("{}-{:08x}", time.as_millis(), u32::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::METHODS;
    use crate::manifest::Capabilities;

    #[test]
    fn method_table_is_consistent() {
        let mut names = std::collections::HashSet::new();
        for entry in METHODS {
            assert!(names.insert(entry.name), "{} 登记了两次", entry.name);
            // prelude 按点拆成 host.dshr.<组>.<名字>：每段都要是合法的标识符，组名不能和方法名冲突。
            assert!(
                entry.name.split('.').count() >= 2
                    && entry.name.split('.').all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric())),
                "{} 不是 组.名字 的形式",
                entry.name
            );
            assert!(!entry.capabilities.is_empty(), "{} 没有要求任何能力", entry.name);
            for capability in entry.capabilities {
                let declared = Capabilities::parse(&[(*capability).to_owned()]).unwrap_or_else(|error| panic!("{}: {error}", entry.name));
                assert_eq!(declared.flag(capability), Some(true), "{}: {capability} 不是不带参数的能力", entry.name);
                // 改宿主数据的方法：声明它的插件的工具要按“交给外部”把关。
                if entry.mutates {
                    assert!(declared.acts_for_user(), "{}: 声明 {capability} 的插件没被当作替用户做事", entry.name);
                }
            }
            assert!(!entry.config_changed || entry.mutates, "{} 改了设置却没标成 mutates", entry.name);
        }
        for entry in METHODS {
            assert!(!names.iter().any(|other| other.starts_with(&format!("{}.", entry.name))), "{} 既是方法又是组", entry.name);
        }
    }
}
