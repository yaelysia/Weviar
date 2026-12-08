//! Project data is resolved at each interaction. The execution device determines
//! native access, while storage locations are relative to the contacted MCP node.
use super::Node;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

impl Node {
    pub(super) fn project_context(
        &self,
        project_id: &str,
        execution: &str,
        directory_id: &str,
        allow_missing: bool,
    ) -> Result<Value> {
        let catalog = self.project_list(Some(project_id))?;
        let unavailable = |reason: &str| -> Result<Value> {
            if allow_missing {
                Ok(json!({"definition_status":"unavailable","reason":reason,"directories":[]}))
            } else {
                anyhow::bail!("{reason}")
            }
        };
        let Some(access_node) = catalog["local_device_id"].as_str() else {
            return unavailable("本机没有有效的织域成员身份");
        };
        let execution = if execution == "local" {
            access_node
        } else {
            execution
        };
        let Some(executor) = catalog["devices"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|d| d["device_id"] == execution)
        else {
            return unavailable("执行设备已退出织域");
        };
        let Some(project) = catalog["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["id"] == project_id)
        else {
            return unavailable("项目已删除或不存在");
        };
        let peers = self.peers.storage_peers();
        let mut directories = project["directories"]
            .as_array()
            .context("项目目录无效")?
            .clone();
        let mut cwd = None;
        for d in &mut directories {
            let owner = d["device_id"].as_str().context("项目目录缺少设备身份")?;
            let active = d["active"] == true;
            let native = active && owner == execution;
            let access = if !active {
                "unavailable"
            } else if native {
                "local"
            } else {
                "weviar_mcp"
            };
            if !directory_id.is_empty() && d["id"] == directory_id {
                ensure!(native, "主工作目录必须属于实际执行设备的当前成员身份");
                cwd = Some(d["path"].clone());
            }
            let location = if !active {
                Value::Null
            } else if owner == access_node {
                json!({"source":"local","path":d["path"],"native_path":true})
            } else {
                peers.iter().find(|p| p.endpoint == owner && p.mesh_member.as_deref() == d["member"].as_str()
                    && p.mesh_incarnation.as_deref() == d["incarnation"].as_str())
                    .map(|p| json!({"source":format!("peer/{owner}"),"path":d["path"],"native_path":true,"connection":p.connection}))
                    .unwrap_or(Value::Null)
            };
            d["access"] = json!(access);
            d["native_available"] = if native {
                d["path_available"].clone()
            } else {
                json!(false)
            };
            d["storage_location"] = location;
        }
        ensure!(
            directory_id.is_empty() || cwd.is_some(),
            "主目录登记已移除，请重新选择"
        );
        Ok(
            json!({"project":{"id":project_id,"name":project["name"]}, "execution_device":execution,
            "execution_member":executor["member"], "execution_incarnation":executor["incarnation"],
            "working_directory":cwd, "main_directory_id":(!directory_id.is_empty()).then_some(directory_id),
            "directories":directories, "mcp_access_device":access_node,
            "remote_access":{"browse_tool":"browse_files","location_field":"storage_location",
                "refresh_capability":"project.workspace.get"}}),
        )
    }
}
