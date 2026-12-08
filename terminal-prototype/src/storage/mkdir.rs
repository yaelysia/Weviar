//! Create one child under the selected directory, on its owning node.
use super::{
    locations,
    rclone::Env,
    runtime::{Host, Runtime},
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Component, Path},
};

fn child_name(name: &str) -> Result<&str> {
    let mut parts = Path::new(name).components();
    ensure!(
        !name.is_empty()
            && !name.contains(['/', '\\'])
            && !name.chars().any(char::is_control)
            && matches!(parts.next(), Some(Component::Normal(_)))
            && parts.next().is_none(),
        "请输入单个文件夹名称。"
    );
    Ok(name)
}

impl Runtime {
    pub(super) fn mkdir(&self, host: &impl Host, request: &Value) -> Result<Value> {
        let name = child_name(request["name"].as_str().context("缺少文件夹名称。")?)?;
        let selected = &request["location"];
        let parent = locations::resolve(self, host, selected, &mut Env::new(), &[])?;
        let local = parent.source == "local";
        let path = locations::join(&parent.path, name, local);
        let mut location = json!({"source":parent.source, "path":path});
        if let Some(peer) = &parent.peer {
            ensure!(
                selected["connection"] == peer.connection.as_str(),
                "请重新选择目标设备的目录。"
            );
            let native_parent =
                if parent.windows_peer() && parent.path.as_bytes().get(2) == Some(&b':') {
                    parent.path.strip_prefix('/').unwrap_or(&parent.path)
                } else {
                    &parent.path
                };
            host.mkdir_on_peer(&peer.endpoint, &peer.connection, native_parent, name)?;
            location["connection"] = json!(peer.connection);
        } else {
            ensure!(local, "请选择设备上的目录。");
            fs::create_dir(&path).with_context(|| format!("无法新建文件夹 {path}"))?;
        }
        self.browse_cache.invalidate(
            &json!({"destination":{"source":parent.source, "path":parent.path}, "target":path}),
        );
        Ok(json!({"location":location, "path":path}))
    }
}
