//! Windows OpenSSH's drive namespace cannot represent a WSL UNC share.
//! Keep the WSL leg local to the enrolled Windows account.
use super::*;
use crate::storage::{dispatch::{Endpoint,wsl_share as share}, reservation::MemberRef};

pub(super) const CAPABILITY: &str = "storage.wsl-project.v1";

pub(super) fn peer_path(location: &Value) -> bool {
    location["source"].as_str().is_some_and(|s| s.starts_with("peer/"))
        && location["path"].as_str().and_then(share).is_some()
}

fn native_path(path: &str) -> Result<String> {
    let tail = share(path).context("请选择有效的 WSL 目录。")?;
    for part in tail.split('/') {
        storage::child_name(part,true).context("WSL 路径包含无效分量。")?;
    }
    Ok(format!(r"\\wsl.localhost\{}",tail.replace('/',r"\")))
}

fn registered_root(path: &str, roots: &[String]) -> Result<PathBuf> {
    let native = native_path(path)?;
    roots.iter().filter_map(|s| native_path(s).ok())
        .filter(|root| native == *root || native.strip_prefix(root).is_some_and(|s|s.starts_with('\\')))
        .max_by_key(String::len).map(PathBuf::from)
        .context("WSL 路径不在当前成员已登记的项目目录内，请刷新项目。")
}

pub(super) fn check_path(state: &Path, path: &str) -> Result<()> {
    ensure!(cfg!(windows) && native_path(path)? == path, "WSL 路径必须由所属 Windows 节点核验。");
    let root = registered_root(path,&super::super::projects::local_directories(state)?)?;
    ensure!(root.is_dir(), "已登记的 WSL 目录不可用，请检查发行版和执行账户。");
    let mut current = root.clone();
    for part in Path::new(path).strip_prefix(&root)?.components() {
        current.push(part);
        ensure!(storage::batch::ordinary(&fs::symlink_metadata(&current)?), "WSL 项目路径包含链接，请选择实际目录。");
    }
    ensure!(dunce::canonicalize(path)?.starts_with(dunce::canonicalize(&root)?),
        "WSL 路径超出已登记的项目目录。");
    Ok(())
}

impl Node {
    fn wsl_owner(&self, location:&Value) -> Result<MemberRef> {
        let id = location["source"].as_str().and_then(|s|s.strip_prefix("peer/")).context("WSL 来源无效。")?;
        let owner = mesh::active(&self.state)?.iter().find(|p|p.endpoint==id)
            .map(MemberRef::from).context("WSL 所属设备已退出织域。")?;
        let (connection,peer)=self.peers.pairing(id)?;
        ensure!(location["connection"]==connection && peer["ssh_user"]==owner.account
            && peer["mesh_member"]==owner.member && peer["mesh_incarnation"]==owner.incarnation,
            "WSL 所属成员或连接已变化，请重新选择。");
        ensure!(self.dispatch_cap(id,CAPABILITY),"所属 Windows 节点尚不支持 WSL 项目存储，请更新后重新探测。");
        Ok(owner)
    }

    pub(super) fn wsl_read(&self, v:&Value) -> Result<Value> {
        let location=&v["location"];
        let owner=self.wsl_owner(location)?;
        let mut request=v.clone();
        request["location"]["source"]=json!("local");
        request["location"]["path"]=json!(native_path(location["path"].as_str().context("缺少 WSL 路径。")?)?);
        request["location"].as_object_mut().unwrap().remove("connection");
        let mut result=manage::invoke(self,&owner.device,"wsl-read",
            &json!({"owner":owner,"request":request}),&location["connection"])?;
        ensure!(self.wsl_owner(location)?==owner,"WSL 所属成员已变化。");
        if result["location"].is_object(){result["location"]=location.clone();}
        if v["action"]=="storage-browse"{result["connection"]=location["connection"].clone();}
        Ok(result)
    }

    pub(super) fn wsl_owned_read(&self, params:&Value) -> Result<Value> {
        let owner:MemberRef=serde_json::from_value(params["owner"].clone())?;
        let request=&params["request"];
        ensure!(owner==MemberRef::local(&self.state)? && request["location"]["source"]=="local"
            && matches!(request["action"].as_str(),Some("storage-browse"|"storage-file-info"|"storage-file-read")),
            "WSL 请求与所属成员或操作不匹配。");
        let path=request["location"]["path"].as_str().context("缺少 WSL 路径。")?;
        check_path(&self.state,path)?;
        let result=self.storage.operate(self,request)?;
        ensure!(owner==MemberRef::local(&self.state)?,"WSL 所属成员已变化。");
        check_path(&self.state,path)?;
        Ok(result)
    }

    pub(super) fn wsl_endpoint(&self, location:&Value) -> Result<Endpoint> {
        ensure!(location["path_error"].is_null() || location["path_error"]==false || location["path_error"]=="",
            "WSL 路径有歧义，请重新选择。");
        let owner=self.wsl_owner(location)?;
        let native=native_path(location["path"].as_str().context("缺少 WSL 路径。")?)?;
        let name=native.rsplit('\\').next().unwrap().to_owned();
        Ok(Endpoint{owner,native,name,wire:String::new(),cloud:None,wsl:true,
            object_id:location.get("object_id").filter(|v|!v.is_null()).cloned()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registered_wsl_path_keeps_distribution_and_component_boundaries() {
        let roots=vec![r"\\wsl.localhost\Demo\home\项目".to_owned()];
        for path in [r"\\wsl$\Demo\home\项目\file.txt","//wsl.localhost/Demo/home/项目/",r"\\?\UNC\wsl.localhost\Demo\home\项目"] {
            assert!(peer_path(&json!({"source":"peer/device","path":path})));
            assert_eq!(registered_root(path,&roots).unwrap(),Path::new(&roots[0]));
        }
        for path in ["//wsl$/Other/home/项目","//wsl$/Demo/home/项目2","//wsl$/Demo/home/项目/../secret",
            "//wsl$/Demo/home/项目/file:stream","//server/share/a","/C:/project","//wsl$/Demo/home/项目/NUL"] {
            assert!(registered_root(path,&roots).is_err(),"{path}");
        }
        assert!(!peer_path(&json!({"source":"local","path":roots[0]})));
    }
}
