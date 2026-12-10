use anyhow::{ensure, Result};
#[cfg(windows)]
use anyhow::Context;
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

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{mem,ptr,os::windows::{ffi::OsStrExt,fs::MetadataExt}};
    use windows_sys::Win32::{Foundation::LocalFree,Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW,ConvertSidToStringSidW,GetNamedSecurityInfoW,SE_FILE_OBJECT},
        ACL,ACE_HEADER,ACCESS_ALLOWED_ACE,GetAce,GetAclInformation,AclSizeInformation,ACL_SIZE_INFORMATION,
        PSECURITY_DESCRIPTOR,SECURITY_ATTRIBUTES,OWNER_SECURITY_INFORMATION,DACL_SECURITY_INFORMATION,
    },Storage::FileSystem::{CreateDirectoryW,FILE_ATTRIBUTE_REPARSE_POINT}};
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
}
