//! Create one child under the selected directory, on its owning node.
use super::{
    locations, native, project_path,
    rclone::{self, Env},
    runtime::{Host, Runtime},
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Component, Path},
};

pub(crate) fn child_name(name: &str, windows: bool) -> Result<&str> {
    let valid_windows = !windows
        || (!name.ends_with([' ', '.'])
            && !name.contains(['<', '>', ':', '"', '|', '?', '*', '\\'])
            && !windows_reserved(name));
    let mut parts = Path::new(name).components();
    ensure!(
        !name.is_empty()
            && valid_windows
            && !name.contains('/')
            && !name.chars().any(char::is_control)
            && matches!(parts.next(), Some(Component::Normal(_)))
            && parts.next().is_none(),
        "请输入单个文件夹名称。"
    );
    Ok(name)
}

fn windows_reserved(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|p| {
        stem.strip_prefix(p).is_some_and(|s| {
            matches!(
                s,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

impl Runtime {
    pub(super) fn mkdir(&self, host: &impl Host, request: &Value) -> Result<Value> {
        let selected = &request["location"];
        let mut env = Env::new();
        let parent = locations::resolve(self, host, selected, &mut env, &[])?;
        let local = parent.source == "local";
        let name = child_name(
            request["name"].as_str().context("缺少文件夹名称。")?,
            parent.windows_peer() || (local && cfg!(windows)),
        )?;
        let exe = rclone::program(&self.app);
        let direct = local && native::plain_local_path(Path::new(&parent.path))
            && native::plain_local_path(Path::new(name))
            && exe.as_deref().map_or_else(|| native::local_without_rclone(&env),
                |exe| native::standard_local(exe, &env));
        let (native_parent, display_name) = if direct {
            (parent.path.clone(), name.to_owned())
        } else {
            let exe = exe.context("此路径需要 Rclone 进行名称转换，请使用包含 Rclone 的织域安装包。")?;
            (project_path::translate(&exe, &parent, false)?, project_path::child_display(&exe, &parent, name)?)
        };
        let path = locations::join(&parent.path, &display_name, local);
        let mut location = json!({"source":parent.source, "path":path});
        if let Some(peer) = &parent.peer {
            ensure!(
                selected["connection"] == peer.connection.as_str(),
                "请重新选择目标设备的目录。"
            );
            host.mkdir_on_peer(&peer.endpoint, &peer.connection, &native_parent, name)?;
            location["connection"] = json!(peer.connection);
        } else {
            ensure!(local, "请选择设备上的目录。");
            let child=Path::new(&native_parent).join(name);
            let claim=super::reservation::Claim::new(&child,true)?;
            host.authorize_copy(&[],||{
                let _jobs=self.jobs.lock().unwrap();
                let jobs=super::runtime::records(&self.folder())?;
                super::reservation::Table::check_jobs(std::slice::from_ref(&claim),&jobs)?;
                let table=if self.state.join("storage-reservations").is_dir(){
                    Some(super::reservation::Table::open(&self.state)?)
                }else{None};
                if let Some(table)=&table{
                    table.reap(&self.state,&|g|self.resource_released(g))?;
                    table.check(std::slice::from_ref(&claim),None)?;
                }
                fs::create_dir(&child).with_context(|| format!("无法新建文件夹 {path}"))?;
                Ok(json!({"accepted":true}))
            })?;
            self.browse_cache.invalidate_native(&child);
        }
        self.browse_cache.invalidate(
            &json!({"destination":{"source":parent.source, "path":parent.path}, "target":path}),
        );
        Ok(json!({"location":location, "path":path}))
    }
}
