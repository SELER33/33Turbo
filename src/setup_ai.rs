use crate::downloader::media::{atomic, hash};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
use toml_edit::{value, Array, DocumentMut, Item, Table};
const SKILL: &str = include_str!("../ai-integrations/skills/33turbo/SKILL.md");
const CLIENTS: [(&str, &str, &str); 5] = [
    ("codex", ".codex/config.toml", ".codex/skills"),
    (
        "antigravity",
        ".gemini/config/mcp_config.json",
        ".gemini/config/skills",
    ),
    ("cursor", ".cursor/mcp.json", ".cursor/skills"),
    ("claude", ".claude.json", ".claude/skills"),
    ("deepseek", ".dsh/cordis.patch.yml", ".dsh/skills"),
];
fn merge(client: &str, old: &str, exe: &str) -> Result<String, String> {
    if client == "codex" {
        let mut doc = old.parse::<DocumentMut>().map_err(|_| "无法解析 Codex TOML")?;
        if !doc.contains_key("mcp_servers") {
            doc["mcp_servers"] = Item::Table(Table::new());
        }
        let servers = doc["mcp_servers"].as_table_mut().ok_or("mcp_servers 必须是表")?;
        if !servers.contains_key("33turbo") {
            servers["33turbo"] = Item::Table(Table::new());
        }
        let s = servers["33turbo"]
            .as_table_mut()
            .ok_or("33turbo 配置格式不兼容")?;
        s["command"] = value(exe);
        let mut args = Array::new();
        args.push("mcp");
        s["args"] = value(args);
        return Ok(doc.to_string());
    }
    if client == "deepseek" {
        let patch = include_str!("../ai-integrations/deepseek-harness/cordis.patch.yml");
        let contents = patch.replace(r#""C:\\Path\\To\\33Turbo.exe""#, &json!(exe).to_string());
        if !old.trim().is_empty() && !old.starts_with("# 33Turbo managed patch\n") {
            return Err("已有自定义 DeepSeek patch，请手动合并".into());
        }
        return Ok(format!("# 33Turbo managed patch\n{contents}"));
    }
    let mut doc = if old.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str::<Value>(old).map_err(|_| "配置不是有效 JSON，未覆盖")?
    };
    let servers = doc
        .as_object_mut()
        .ok_or("配置必须是对象")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("mcpServers 必须是对象")?;
    let entry = servers
        .entry("33turbo")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("33turbo 必须是对象")?;
    entry.insert("command".into(), json!(exe));
    entry.insert("args".into(), json!(["mcp"]));
    if client == "claude" {
        entry.insert("type".into(), json!("stdio"));
    }
    serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())
}
fn update(path: &Path, next: Option<&str>, action: &str) -> Result<(), String> {
    let name = path.file_name().ok_or("缺少文件名")?.to_string_lossy();
    let backup = path.with_file_name(format!("{name}.33turbo-backup"));
    let stamp = path.with_file_name(format!("{name}.33turbo-state"));
    if path.is_symlink() || backup.is_symlink() || stamp.is_symlink() {
        return Err("不修改符号链接".into());
    }
    let old = if path.exists() {
        Some(fs::read(path).map_err(|e| e.to_string())?)
    } else {
        None
    };
    if action == "check" {
        return if old.as_deref() == next.map(str::as_bytes) {
            Ok(())
        } else {
            Err("未安装或配置不匹配".into())
        };
    }
    let prev = if stamp.exists() {
        Some(fs::read_to_string(&stamp).map_err(|e| e.to_string())?)
    } else {
        None
    };
    if let Some(ref s) = prev {
        let (installed, initial) = s.split_once(' ').ok_or("备份记录格式错误")?;
        if old.as_ref().is_none_or(|b| hash(b) != installed) {
            return Err("安装后文件已变化，保留当前配置和备份".into());
        }
        if initial != "new" && hash(&fs::read(&backup).map_err(|e| e.to_string())?) != initial {
            return Err("备份不完整".into());
        }
        if action == "uninstall" {
            if initial == "new" {
                fs::remove_file(path).map_err(|e| e.to_string())?;
            } else {
                fs::rename(&backup, path).map_err(|e| e.to_string())?;
            }
            fs::remove_file(stamp).map_err(|e| e.to_string())?;
            return Ok(());
        }
    } else if action == "uninstall" {
        return Ok(());
    }
    let bytes = next.ok_or("缺少目标配置")?.as_bytes();
    if old.as_deref() == Some(bytes) {
        return Ok(());
    }
    fs::create_dir_all(path.parent().ok_or("缺少目录")?).map_err(|e| e.to_string())?;
    if prev.is_none() && backup.exists() {
        return Err("已有备份，未覆盖".into());
    }
    if prev.is_none() {
        if let Some(b) = &old {
            atomic(&backup, b).map_err(|e| e.to_string())?;
        }
    }
    let original = if backup.exists() {
        hash(&fs::read(&backup).map_err(|e| e.to_string())?)
    } else {
        "new".into()
    };
    atomic(path, bytes).map_err(|e| e.to_string())?;
    if let Err(err) = atomic(&stamp, format!("{} {original}", hash(bytes)).as_bytes()) {
        if let Some(b) = old {
            let _ = atomic(path, &b);
        } else {
            let _ = fs::remove_file(path);
        }
        return Err(err.to_string());
    }
    Ok(())
}
fn configure(home: &Path, exe: &str, target: &str, action: &str) -> Result<(), String> {
    let mut count = 0;
    let mut errors = vec![];
    for (client, file, skills) in CLIENTS {
        let path = home.join(file);
        let skill = home.join(skills).join("33turbo/SKILL.md");
        if target == "auto" {
            if !path.exists()
                && !home.join(file.split('/').next().unwrap_or("")).is_dir()
                && !(client == "claude" && home.join(".claude").is_dir())
            {
                continue;
            }
        } else if client != target {
            continue;
        }
        count += 1;
        let result = (|| -> Result<(), String> {
            if action == "uninstall" {
                update(&path, None, action)?;
                return update(&skill, None, action);
            }
            let old = if path.exists() {
                fs::read_to_string(&path).map_err(|e| e.to_string())?
            } else {
                String::new()
            };
            let merged = merge(client, &old, exe)?;
            update(&path, Some(&merged), action)?;
            update(&skill, Some(SKILL), action)
        })();
        match result {
            Ok(()) => println!("{client}: {action} OK"),
            Err(e) => errors.push(format!("{client}: {e}")),
        }
    }
    if count == 0 {
        return Err("未检测到客户端，请使用 --client 指定目标".into());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}
pub fn run(client: &str, action: &str) -> Result<(), String> {
    #[cfg(all(debug_assertions, not(test)))]
    let home = crate::debug_dirs::home_dir().ok_or("找不到用户目录")?;
    #[cfg(any(not(debug_assertions), test))]
    let home = dirs::home_dir().ok_or("找不到用户目录")?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if action == "check" {
        let mut child = Command::new(&exe)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        child
            .stdin
            .take()
            .ok_or("无输入管道")?
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
            .map_err(|e| e.to_string())?;
        let output = child.wait_with_output().map_err(|e| e.to_string())?;
        let reply: Value = serde_json::from_slice(&output.stdout).map_err(|_| "MCP 无响应")?;
        if reply["result"]["tools"].as_array().is_none_or(|t| t.len() != 6) {
            return Err("MCP 工具不完整".into());
        }
        println!("MCP stdio: 6 tools OK");
    }
    configure(&home, exe.to_str().ok_or("路径编码不支持")?, client, action)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip() {
        let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        for (client, file, _) in CLIENTS {
            let path = home.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = match client {
                "codex" => "# note\nmodel = 'test'\n",
                "deepseek" => "",
                _ => r#"{"other":true}"#,
            };
            fs::write(&path, original).unwrap();
            for action in ["install", "install", "check", "uninstall"] {
                configure(&home, r"C:\Apps\33Turbo.exe", client, action).unwrap();
            }
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
        fs::remove_dir_all(home).unwrap();
    }
    #[test]
    fn refuses_unrelated_edits() {
        let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        configure(&home, "test", "cursor", "install").unwrap();
        let path = home.join(".cursor/mcp.json");
        fs::write(&path, "{}").unwrap();
        assert!(configure(&home, "test", "cursor", "uninstall").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "{}");
        fs::remove_dir_all(home).unwrap();
    }
}
