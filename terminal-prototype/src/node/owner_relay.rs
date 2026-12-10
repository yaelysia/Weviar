//! Persistent Unix SSH relay. Verify the final TCP service before relaying bytes.
use anyhow::{ensure, Result};
use std::{fs, io::{self, Read, Write}, net::{Ipv4Addr,TcpStream,Shutdown}, path::{Path,PathBuf}, time::Duration};

pub(crate) struct Binding(PathBuf);
impl Binding {
    pub(crate) fn publish(app: &Path, port: u16) -> Result<Self> {
        let base=super::data_home()?;
        super::private_directory(&base)?;
        use std::os::unix::fs::MetadataExt;
        let meta=fs::symlink_metadata(&base)?;
        ensure!(meta.is_dir() && meta.uid()==unsafe{libc::geteuid()} && meta.mode()&0o022==0,"管理安装目录权限异常。");
        let home=base.join("management");
        super::private_directory(&home)?;
        crate::terminal_client::check_directory(&home)?;
        let program=super::runtime_launcher(app)?;
        let path=home.join(format!("Wevia-management-{port}"));
        let temp=tempfile::NamedTempFile::new_in(&home)?;
        fs::copy(program,temp.path())?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(temp.path(),fs::Permissions::from_mode(0o700))?;
        temp.persist(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Binding {fn drop(&mut self){let _=fs::remove_file(&self.0);}}

pub fn relay(port:u16)->Result<()> {
    ensure!(port!=0,"管理端口无效。");
    let stream=TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST,port).into(),Duration::from_secs(5))?;
    crate::system::verify_socket_server(&stream,None)?;
    stream.set_nodelay(true)?;
    let mut input=stream.try_clone()?;
    std::thread::spawn(move|| {
        let _=io::copy(&mut io::stdin().lock(),&mut input);
        let _=input.shutdown(Shutdown::Write);
    });
    let mut output=io::stdout().lock();
    let mut stream=stream;
    let result=(||->io::Result<()> {
        let mut buffer=[0u8;32*1024];
        loop {
            let count=match stream.read(&mut buffer) {
                Ok(0)=>return Ok(()), Ok(count)=>count,
                Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
                Err(e)=>return Err(e),
            };
            output.write_all(&buffer[..count])?; output.flush()?;
        }
    })();
    let _=stream.shutdown(Shutdown::Both);
    result?; output.flush()?; Ok(())
}
