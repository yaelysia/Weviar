use anyhow::{ensure, Context, Result};
use std::{fs,path::{Path,PathBuf}};

pub(super) fn runtime()->Result<PathBuf> {
    #[cfg(unix)]
    let base=crate::node::data_home()?;
    #[cfg(windows)]
    let base=PathBuf::from(std::env::var_os("USERPROFILE").context("无法读取账户目录。")?)
        .join("AppData/Local/ClaudeWorkbench");
    crate::node::private_directory(&base)?;
    #[cfg(unix)] {
        use std::os::unix::fs::MetadataExt;
        let meta=fs::symlink_metadata(&base)?;
        ensure!(meta.is_dir() && meta.uid()==unsafe{libc::geteuid()} && meta.mode()&0o022==0,"控制台账户目录权限异常。");
    }
    let path=base.join("console-runtime");
    #[cfg(unix)] {
        use std::os::unix::fs::DirBuilderExt;
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(())=>{}, Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>{}, Err(e)=>return Err(e.into()),
        }
        crate::terminal_client::check_directory(&path)?;
    }
    #[cfg(windows)] {windows::directory(&path)?;}
    Ok(path)
}
pub(super) fn check_file(path:&Path)->Result<()> {
    let meta=fs::symlink_metadata(path)?;
    ensure!(meta.is_file(),"控制台定位记录不是普通文件。");
    #[cfg(unix)] {
        use std::os::unix::fs::MetadataExt;
        ensure!(meta.uid()==unsafe{libc::geteuid()} && meta.mode()&0o077==0,"控制台定位记录权限异常。");
    }
    #[cfg(windows)] {windows::check(path,false)?;}
    Ok(())
}

pub(super) fn write_json(path:&Path,value:&serde_json::Value)->Result<()> {
    use std::{io::Write,time::{Duration,Instant}};
    let parent=path.parent().context("控制台定位记录缺少父目录。")?;
    #[cfg(windows)]
    let mut temporary=tempfile::Builder::new().make_in(parent,windows::file)?;
    #[cfg(not(windows))]
    let mut temporary=tempfile::NamedTempFile::new_in(parent)?;
    // Windows tokens may default a new file's owner to Administrators. The
    // descriptor must name the actual account, just like its private parent.
    // Establish both ownership and the DACL when creating the temporary file,
    // before it contains a credential or becomes visible as a JSON descriptor.
    serde_json::to_writer(&mut temporary,value)?;
    temporary.flush()?;
    let deadline=Instant::now()+Duration::from_secs(1);
    loop {
        match temporary.persist(path) {
            Ok(_)=>return Ok(()),
            Err(error) if cfg!(windows) && matches!(error.error.raw_os_error(),Some(5|32|33))
                && Instant::now()<deadline=>{
                temporary=error.file;
                std::thread::sleep(Duration::from_millis(20));
            },
            Err(error)=>return Err(error.error.into()),
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{mem,ptr,os::windows::{ffi::OsStrExt,fs::MetadataExt,io::FromRawHandle}};
    use windows_sys::Win32::{Foundation::{LocalFree,INVALID_HANDLE_VALUE,GENERIC_READ,GENERIC_WRITE},Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW,ConvertSidToStringSidW,GetNamedSecurityInfoW,SE_FILE_OBJECT},
        ACL,ACE_HEADER,ACCESS_ALLOWED_ACE,GetAce,GetAclInformation,AclSizeInformation,ACL_SIZE_INFORMATION,
        PSECURITY_DESCRIPTOR,SECURITY_ATTRIBUTES,OWNER_SECURITY_INFORMATION,DACL_SECURITY_INFORMATION,
    },Storage::FileSystem::{CreateDirectoryW,CreateFileW,CREATE_NEW,FILE_ATTRIBUTE_NORMAL,FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_SHARE_READ,FILE_SHARE_WRITE,FILE_SHARE_DELETE}};
    fn wide(path:&Path)->Vec<u16>{path.as_os_str().encode_wide().chain(Some(0)).collect()}
    fn sid_text(sid:*mut std::ffi::c_void)->Result<String> {
        ensure!(!sid.is_null(),"控制台目录没有账户所有者。");
        let mut text=ptr::null_mut();
        ensure!(unsafe{ConvertSidToStringSidW(sid,&mut text)}!=0,"无法验证控制台目录账户。");
        let result=unsafe {
            let length=(0..).take_while(|i|*text.add(*i)!=0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(text,length))
        };
        unsafe{LocalFree(text.cast());} Ok(result)
    }
    pub(super) fn check(path:&Path,directory:bool)->Result<()> {
        let meta=fs::symlink_metadata(path)?;
        ensure!(meta.is_dir()==directory && meta.file_attributes()&FILE_ATTRIBUTE_REPARSE_POINT==0,"控制台私有路径无效。");
        let mut owner=ptr::null_mut();let mut dacl:*mut ACL=ptr::null_mut();let mut raw=ptr::null_mut();
        let code=unsafe{GetNamedSecurityInfoW(wide(path).as_ptr(),SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION|DACL_SECURITY_INFORMATION,&mut owner,ptr::null_mut(),&mut dacl,ptr::null_mut(),&mut raw)};
        ensure!(code==0,"无法读取控制台目录权限。");
        struct Descriptor(PSECURITY_DESCRIPTOR);impl Drop for Descriptor{fn drop(&mut self){unsafe{LocalFree(self.0);}}}
        let _descriptor=Descriptor(raw);
        let expected=crate::system::current_user_sid()?;
        ensure!(sid_text(owner)?==expected && !dacl.is_null(),"控制台目录账户或权限异常。");
        let mut info:ACL_SIZE_INFORMATION=unsafe{mem::zeroed()};
        ensure!(unsafe{GetAclInformation(dacl,(&mut info as *mut ACL_SIZE_INFORMATION).cast(),mem::size_of_val(&info) as u32,AclSizeInformation)}!=0,"无法验证控制台目录权限。");
        for i in 0..info.AceCount {
            let mut ace=ptr::null_mut();
            ensure!(unsafe{GetAce(dacl,i,&mut ace)}!=0,"无法验证控制台目录权限。");
            let header=unsafe{&*(ace as *const ACE_HEADER)};
            // Only a direct account ACE is permitted in this dedicated runtime.
            ensure!(header.AceType==0,"控制台目录包含非预期授权。");
            let allowed=unsafe{&*(ace as *const ACCESS_ALLOWED_ACE)};
            ensure!(sid_text((&allowed.SidStart as *const u32).cast_mut().cast())?==expected,
                "控制台私有目录向其他账户开放。");
        }
        ensure!(info.AceCount>0,"控制台目录没有有效授权。"); Ok(())
    }
    pub(super) fn directory(path:&Path)->Result<()> {
        if !path.exists() {
            let sid=crate::system::current_user_sid()?;
            let sddl:Vec<u16>=format!("O:{sid}D:P(A;OICI;FA;;;{sid})").encode_utf16().chain(Some(0)).collect();
            let mut raw=ptr::null_mut();
            ensure!(unsafe{ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(),1,&mut raw,ptr::null_mut())}!=0,"无法创建控制台私有权限。");
            let mut attributes=SECURITY_ATTRIBUTES{nLength:mem::size_of::<SECURITY_ATTRIBUTES>() as u32,lpSecurityDescriptor:raw,bInheritHandle:0};
            let ok=unsafe{CreateDirectoryW(wide(path).as_ptr(),&mut attributes)};
            let error=std::io::Error::last_os_error();unsafe{LocalFree(raw);}
            if ok==0 && error.kind()!=std::io::ErrorKind::AlreadyExists {return Err(error.into());}
        }
        check(path,true)
    }
    pub(super) fn file(path:&Path)->std::io::Result<fs::File> {
        let sid=crate::system::current_user_sid()?;
        let sddl:Vec<u16>=format!("O:{sid}D:P(A;;FA;;;{sid})").encode_utf16().chain(Some(0)).collect();
        let mut raw=ptr::null_mut();
        if unsafe{ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(),1,&mut raw,ptr::null_mut())}==0 {
            return Err(std::io::Error::last_os_error());
        }
        let attributes=SECURITY_ATTRIBUTES{nLength:mem::size_of::<SECURITY_ATTRIBUTES>() as u32,lpSecurityDescriptor:raw,bInheritHandle:0};
        let handle=unsafe{CreateFileW(wide(path).as_ptr(),GENERIC_READ|GENERIC_WRITE,
            FILE_SHARE_READ|FILE_SHARE_WRITE|FILE_SHARE_DELETE,&attributes,CREATE_NEW,FILE_ATTRIBUTE_NORMAL,ptr::null_mut())};
        let error=std::io::Error::last_os_error();
        unsafe{LocalFree(raw);}
        if handle==INVALID_HANDLE_VALUE{return Err(error);}
        Ok(unsafe{fs::File::from_raw_handle(handle)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn published_records_keep_the_account_owner_and_private_permissions() {
        let root=tempfile::tempdir().unwrap();
        let path=root.path().join("locator.json");
        for generation in 0..2 {
            let value=serde_json::json!({"generation":generation});
            write_json(&path,&value).unwrap();
            check_file(&path).unwrap();
            assert_eq!(crate::node::json_file(&path).unwrap(),value);
        }
        assert_eq!(fs::read_dir(root.path()).unwrap().count(),1);
    }
}
