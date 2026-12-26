//! Detached Android descriptors transfer ownership exactly once to Rust.
//! Dropping/cancelling the owning stream closes the descriptor. Pipe-like
//! providers use nonblocking readiness; sequential streams never require seek.
use super::{ReadStream, WriteStream};
use crate::rpc::{ErrorCode, RpcError};

#[derive(Debug)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct NativeFd {
    pub fd: i32,
    /// Physical start offset in this descriptor (e.g. an AssetFileDescriptor).
    pub offset: u64,
    pub length: Option<u64>,
}
#[cfg(unix)]
impl Drop for NativeFd {
    fn drop(&mut self) {
        // A cancelled callback future may discard a returned descriptor before
        // conversion to an async stream. The record itself owns it until take.
        if self.fd >= 0 { unsafe { libc::close(self.fd); } self.fd = -1; }
    }
}
fn failure(error: impl std::fmt::Display) -> RpcError {
    RpcError::before(ErrorCode::CapabilityUnavailable,format!("平台文件描述符不可用：{error}"))
}
impl NativeFd {
    #[cfg(unix)]
    pub fn into_reader(self) -> Result<ReadStream,RpcError> {
        use tokio::io::AsyncReadExt;
        let length=self.length;
        let stream=unix::take(self)?;
        let reader:super::BoxReader=match length {
            Some(length)=>Box::new(stream.take(length)),None=>Box::new(stream),
        };
        Ok(ReadStream {reader,length})
    }
    #[cfg(unix)]
    pub async fn into_verified_append(self, offset:u64, expected:&str) -> Result<WriteStream,RpcError> {
        use sha2::{Digest,Sha256};
        use tokio::io::{AsyncReadExt,AsyncSeekExt};
        let length = self.length;
        let conflict = || RpcError::before(ErrorCode::Conflict,"续写文件长度或已有内容不匹配。");
        if offset == 0 || self.offset != offset { return Err(conflict()); }
        let unix::Stream::File(mut file) = unix::take(self)? else { return Err(conflict()); };
        if file.metadata().await.map_err(failure)?.len() != offset { return Err(conflict()); }
        file.rewind().await.map_err(failure)?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0u8;128*1024];
        let mut left = offset;
        while left != 0 {
            let n = left.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..n]).await.map_err(failure)?;
            hash.update(&buffer[..n]);
            left -= n as u64;
        }
        if format!("{:x}",hash.finalize()) != expected || file.metadata().await.map_err(failure)?.len()!=offset {
            return Err(conflict());
        }
        Ok(WriteStream {writer:Box::new(unix::BoundedWriter {stream:unix::Stream::File(file),remaining:length})})
    }
    #[cfg(not(unix))]
    pub async fn into_verified_append(self,_offset:u64,_expected:&str) -> Result<WriteStream,RpcError> {
        Err(failure("此平台不接受 Android FD。"))
    }
    #[cfg(unix)]
    pub fn into_writer(self) -> Result<WriteStream,RpcError> {
        let length=self.length;
        let stream=unix::take(self)?;
        Ok(WriteStream {writer:Box::new(unix::BoundedWriter {stream,remaining:length})})
    }
    #[cfg(not(unix))]
    pub fn into_reader(self) -> Result<ReadStream,RpcError> {Err(failure("此平台不接受 Android FD。"))}
    #[cfg(not(unix))]
    pub fn into_writer(self) -> Result<WriteStream,RpcError> {Err(failure("此平台不接受 Android FD。"))}
}

#[cfg(unix)]
mod unix {
    use super::{failure,NativeFd};
    use crate::rpc::RpcError;
    use std::{fs::File,io::{self,Seek,SeekFrom},os::fd::{AsRawFd,FromRawFd},pin::Pin,task::{Context,Poll}};
    use tokio::io::{AsyncRead,AsyncWrite,ReadBuf,unix::AsyncFd};

    pub enum Stream { File(tokio::fs::File), Pipe(Option<AsyncFd<File>>) }
    pub fn take(mut descriptor:NativeFd)->Result<Stream,RpcError> {
        if descriptor.fd<0 {return Err(failure("无效 FD。"));}
        // SAF adapter called detachFd. From this line every error also drops
        // the single Rust owner; Kotlin must never close/reuse this descriptor.
        let raw=descriptor.fd;
        descriptor.fd=-1;
        let mut file=unsafe {File::from_raw_fd(raw)};
        if descriptor.offset!=0 {file.seek(SeekFrom::Start(descriptor.offset)).map_err(failure)?;}
        if file.metadata().map_err(failure)?.is_file() {
            return Ok(Stream::File(tokio::fs::File::from_std(file)));
        }
        let flags=unsafe {libc::fcntl(file.as_raw_fd(),libc::F_GETFL)};
        if flags<0 {return Err(failure(io::Error::last_os_error()));}
        if unsafe {libc::fcntl(file.as_raw_fd(),libc::F_SETFL,flags|libc::O_NONBLOCK)}<0 {
            return Err(failure(io::Error::last_os_error()));
        }
        // SAFETY: File exclusively owns the descriptor; its number cannot change
        // or be closed before AsyncFd is dropped. O_NONBLOCK was set above.
        Ok(Stream::Pipe(Some(unsafe {AsyncFd::register(file)}.map_err(failure)?)))
    }
    impl AsyncRead for Stream {
        fn poll_read(self:Pin<&mut Self>,cx:&mut Context<'_>,buffer:&mut ReadBuf<'_>)->Poll<io::Result<()>> {
            match self.get_mut() {
                Self::File(file)=>Pin::new(file).poll_read(cx,buffer),
                Self::Pipe(None)=>Poll::Ready(Ok(())),
                Self::Pipe(Some(pipe))=>loop {
                    let mut ready=std::task::ready!(pipe.poll_read_ready(cx))?;
                    let result=ready.try_io(|value|{
                        let unfilled=buffer.initialize_unfilled();
                        let size=unsafe {libc::read(value.as_raw_fd(),unfilled.as_mut_ptr().cast(),unfilled.len())};
                        if size<0 {Err(io::Error::last_os_error())} else {Ok(size as usize)}
                    });
                    match result {
                        Ok(Ok(size))=>{buffer.advance(size);return Poll::Ready(Ok(()));}
                        Ok(Err(error))=>return Poll::Ready(Err(error)),
                        Err(_)=>continue,
                    }
                },
            }
        }
    }
    impl AsyncWrite for Stream {
        fn poll_write(self:Pin<&mut Self>,cx:&mut Context<'_>,bytes:&[u8])->Poll<io::Result<usize>> {
            match self.get_mut() {
                Self::File(file)=>Pin::new(file).poll_write(cx,bytes),
                Self::Pipe(None)=>Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
                Self::Pipe(Some(pipe))=>loop {
                    let mut ready=std::task::ready!(pipe.poll_write_ready(cx))?;
                    let result=ready.try_io(|value|{
                        let size=unsafe {libc::write(value.as_raw_fd(),bytes.as_ptr().cast(),bytes.len())};
                        if size<0 {Err(io::Error::last_os_error())} else {Ok(size as usize)}
                    });
                    match result {Ok(result)=>return Poll::Ready(result),Err(_)=>continue}
                },
            }
        }
        fn poll_flush(self:Pin<&mut Self>,cx:&mut Context<'_>)->Poll<io::Result<()>> {
            match self.get_mut() {Self::File(file)=>Pin::new(file).poll_flush(cx),Self::Pipe(_)=>Poll::Ready(Ok(()))}
        }
        fn poll_shutdown(self:Pin<&mut Self>,cx:&mut Context<'_>)->Poll<io::Result<()>> {
            match self.get_mut() {
                Self::File(file)=>Pin::new(file).poll_shutdown(cx),
                Self::Pipe(pipe)=>{pipe.take();Poll::Ready(Ok(()))}
            }
        }
    }
    pub struct BoundedWriter {pub stream:Stream,pub remaining:Option<u64>}
    impl crate::storage::StorageWriter for BoundedWriter {
        fn file(&self) -> Option<&tokio::fs::File> {
            match &self.stream { Stream::File(file) => Some(file), Stream::Pipe(_) => None }
        }
    }
    impl AsyncWrite for BoundedWriter {
        fn poll_write(self:Pin<&mut Self>,cx:&mut Context<'_>,bytes:&[u8])->Poll<io::Result<usize>> {
            let this=self.get_mut();
            let allowed=this.remaining.map(|n|n.min(bytes.len() as u64) as usize).unwrap_or(bytes.len());
            if allowed==0 && !bytes.is_empty() {return Poll::Ready(Err(io::Error::other("平台 FD 长度上限已达到。")));}
            match Pin::new(&mut this.stream).poll_write(cx,&bytes[..allowed]) {
                Poll::Ready(Ok(size))=>{if let Some(left)=&mut this.remaining {*left-=size as u64;}Poll::Ready(Ok(size))}
                other=>other,
            }
        }
        fn poll_flush(self:Pin<&mut Self>,cx:&mut Context<'_>)->Poll<io::Result<()>> {Pin::new(&mut self.get_mut().stream).poll_flush(cx)}
        fn poll_shutdown(self:Pin<&mut Self>,cx:&mut Context<'_>)->Poll<io::Result<()>> {Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)}
    }
}

#[cfg(all(unix,test))]
#[tokio::test]
async fn resume_validates_prefix_before_writing_on_the_same_fd() {
    use std::os::fd::IntoRawFd;
    use sha2::{Digest,Sha256};
    use tokio::io::AsyncWriteExt;
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), b"start").unwrap();
    let fd = || NativeFd {fd:tmp.reopen().unwrap().into_raw_fd(),offset:5,length:Some(3)};
    assert!(fd().into_verified_append(5, "bad").await.is_err());
    assert_eq!(std::fs::read(tmp.path()).unwrap(),b"start");
    let mut stream=fd().into_verified_append(5,&format!("{:x}",Sha256::digest(b"start"))).await.unwrap();
    stream.writer.write_all(b"end").await.unwrap();
    stream.writer.shutdown().await.unwrap();
    assert_eq!(std::fs::read(tmp.path()).unwrap(),b"startend");
}
