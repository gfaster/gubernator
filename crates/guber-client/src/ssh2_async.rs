//! async wrappers around the ssh2 crate
//!
//! Currently it just spawns a blocking task for every object

use std::{
    any::Any,
    net::TcpStream,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{ready, Poll},
};

use ssh2::{libssh2_sys as raw, OpenFlags, Session, Sftp};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot},
};

type SendMsg<T> = Box<dyn FnOnce(&mut T) + Send + Sync>;

type SendMsgSession = SendMsg<Session>;
type SendMsgSftp = SendMsg<Sftp>;
type SendMsgFile = SendMsg<ssh2::File>;

fn run_subsystem<T: Send + 'static, Extra: Send + 'static>(
    mut main: T,
    extra: Extra,
) -> mpsc::Sender<SendMsg<T>> {
    let (snd, mut rcv) = mpsc::channel::<SendMsg<T>>(3);
    tokio::task::spawn_blocking(move || {
        let _extra = extra;
        while let Some(msg) = rcv.blocking_recv() {
            let now = std::time::Instant::now();
            msg(&mut main);
            let delay = std::time::Duration::from_secs(0);
            if let Some(remain) = delay.checked_sub(now.elapsed()) {
                std::thread::sleep(remain);
            }
        }
    });
    snd
}

/// async wrapper to [`ssh2::Session`]
pub struct SessionAsync {
    ch: mpsc::Sender<SendMsgSession>,
}

impl SessionAsync {
    pub fn new(mut sess: Session, stream: TcpStream) -> std::io::Result<Self> {
        stream.set_nonblocking(false)?;
        sess.set_tcp_stream(stream.as_raw_fd());
        let ch = run_subsystem(sess, stream);
        Ok(Self { ch })
    }

    async fn call_ref<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Session) -> R + Send + Sync + 'static,
    ) -> R {
        let (snd, rcv) = oneshot::channel();
        let f = |sess: &mut Session| {
            let _ = snd.send(f(sess));
        };
        self.ch.send(Box::new(f)).await.expect("closed");
        rcv.await.expect("closed")
    }

    async fn call_mut<R: Send + 'static>(
        &mut self,
        f: impl FnOnce(&mut Session) -> R + Send + Sync + 'static,
    ) -> R {
        self.call_ref(f).await
    }
}

// wrapper methods
#[allow(dead_code)]
impl SessionAsync {
    pub async fn disconnect(self) {}

    pub async fn handshake(&mut self) -> Result<(), ssh2::Error> {
        self.call_mut(|s| s.handshake()).await
    }

    pub async fn userauth_agent(&self, username: &str) -> Result<(), ssh2::Error> {
        let username = String::from(username);
        self.call_ref(move |s| s.userauth_agent(&username)).await
    }

    pub async fn userauth_password(
        &self,
        username: &str,
        password: &str,
    ) -> Result<(), ssh2::Error> {
        let username = String::from(username);
        let password = String::from(password);
        self.call_ref(move |s| s.userauth_password(&username, &password))
            .await
    }

    pub async fn userauth_banner(&self) -> Result<Option<String>, ssh2::Error> {
        self.call_ref(|s| s.userauth_banner().map(|b| b.map(String::from)))
            .await
    }

    pub async fn userauth_pubkey_file(
        &self,
        username: &str,
        pubkey: Option<&Path>,
        privatekey: &Path,
    ) -> Result<(), ssh2::Error> {
        let username = String::from(username);
        let pubkey = pubkey.map(PathBuf::from);
        let privatekey = privatekey.to_path_buf();
        self.call_ref(move |s| {
            s.userauth_pubkey_file(&username, pubkey.as_deref(), &privatekey, None)
        })
        .await
    }

    pub async fn userauth_list(&self, username: &str) -> Result<String, ssh2::Error> {
        let username = String::from(username);
        self.call_ref(move |s| s.auth_methods(&username).map(String::from))
            .await
    }

    pub async fn trace(&self, bitmask: ssh2::TraceFlags) {
        self.call_ref(move |s| s.trace(bitmask)).await
    }

    /// sets up sftp connection.
    ///
    /// Needs to be put in an Arc since even though [`ssh2::Session`] is Clone (it uses an
    /// Arc itself), we also have the tokio tcp stream that is not Clone
    pub async fn sftp(self: Arc<Self>) -> Result<SftpAsync, ssh2::Error> {
        let sftp = self.call_ref(|s| s.sftp()).await?;
        let ch = run_subsystem(sftp, ());
        Ok(SftpAsync { ch: ch })
    }
}

/// wrapper around [`Sftp`].
pub struct SftpAsync {
    ch: mpsc::Sender<SendMsgSftp>,
}

impl SftpAsync {
    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Sftp) -> std::result::Result<T, ssh2::Error> + Send + Sync + 'static,
    ) -> Result<T, ssh2::Error> {
        let (snd, rcv) = oneshot::channel();
        let f = move |sess: &mut Sftp| {
            let _ = snd.send(f(sess));
        };
        self.ch.send(Box::new(f)).await.expect("closed");
        rcv.await.expect("closed")
    }
}

// wrapper methods
#[allow(dead_code)]
impl SftpAsync {
    async fn _open_mode(
        self: &Arc<Self>,
        filename: &Path,
        flags: OpenFlags,
        mode: i32,
        open_type: ssh2::OpenType,
    ) -> Result<FileAsync, ssh2::Error> {
        let filename = PathBuf::from(filename);
        let file = self
            .call(move |s| s.open_mode(filename, flags, mode, open_type))
            .await?;

        let ch = run_subsystem(file, ());

        Ok(FileAsync { ch, fut: None })
    }

    pub async fn open_mode<P: AsRef<Path>>(
        self: &Arc<Self>,
        filename: P,
        flags: OpenFlags,
        mode: i32,
        open_type: ssh2::OpenType,
    ) -> Result<FileAsync, ssh2::Error> {
        self._open_mode(filename.as_ref(), flags, mode, open_type)
            .await
    }

    pub async fn opendir<P: AsRef<Path>>(
        self: &Arc<Self>,
        dirname: P,
    ) -> Result<FileAsync, ssh2::Error> {
        self._open_mode(dirname.as_ref(), OpenFlags::READ, 0, ssh2::OpenType::Dir)
            .await
    }

    pub async fn open<P: AsRef<Path>>(
        self: &Arc<Self>,
        filename: P,
    ) -> Result<FileAsync, ssh2::Error> {
        self._open_mode(
            filename.as_ref(),
            OpenFlags::READ,
            0o644,
            ssh2::OpenType::File,
        )
        .await
    }

    pub async fn readdir<P: AsRef<Path>>(
        self: &Arc<Self>,
        dirname: P,
    ) -> Result<DirIter, ssh2::Error> {
        self.opendir(dirname).await.map(DirIter)
    }

    pub async fn shutdown(self) {
        drop(self)
    }
}

/// wrapper around [`ssh2::File`].
pub struct FileAsync {
    ch: mpsc::Sender<SendMsgFile>,
    // FIXME: make this less horrible
    fut: Option<Pin<Box<dyn Future<Output = Box<dyn Any + Send>> + Send + Sync>>>,
}

impl FileAsync {
    async fn call_static<T, F>(
        ch: mpsc::Sender<SendMsgFile>,
        f: F,
    ) -> T
    where
        T: Send + Sync + 'static,
        F: FnOnce(&mut ssh2::File) -> T,
        F: Send + Sync + 'static
    {
        let (snd, rcv) = oneshot::channel();
        let f = move |sess: &mut ssh2::File| {
            let _ = snd.send(f(sess));
        };
        ch.send(Box::new(f)).await.expect("closed");
        rcv.await.expect("closed")
    }

    async fn call<T: Send + 'static>(
        &mut self,
        f: impl FnOnce(&mut ssh2::File) -> T + Send + Sync + 'static,
    ) -> T {
        let (snd, rcv) = oneshot::channel();
        let f = move |sess: &mut ssh2::File| {
            let _ = snd.send(f(sess));
        };
        self.ch.send(Box::new(f)).await.expect("closed");
        rcv.await.expect("closed")
    }

    fn call_poll<T: Send + Sync + 'static>(
        &mut self,
        cx: &mut std::task::Context,
        f: impl FnOnce(&mut ssh2::File) -> T + Send + Sync + 'static,
    ) -> Poll<T> {
        let fut = self.fut.get_or_insert_with(|| {
            let ch = self.ch.clone();
            let bx = Box::pin(async move {
                let ret = Box::new(Self::call_static(ch, f).await);
                ret as Box<dyn Any + Send>
            });
            bx as _
        });
        let res = ready!(fut.as_mut().poll(cx));
        self.fut = None;
        let res = res.downcast::<T>().ok().expect("type mismatch");
        Poll::Ready(*res)
    }
}

// wrapper methods
#[allow(dead_code)]
impl FileAsync {
    pub async fn stat(&mut self) -> Result<ssh2::FileStat, ssh2::Error> {
        self.call(|s| s.stat()).await
    }

    pub async fn readdir(&mut self) -> Result<(PathBuf, ssh2::FileStat), ssh2::Error> {
        self.call(|s| s.readdir()).await
    }

    pub async fn fsync(&mut self) -> Result<(), ssh2::Error> {
        self.call(|s| s.fsync()).await
    }

    pub async fn close(self) {
        drop(self);
    }
}

impl AsyncRead for FileAsync {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        use std::io::Read;

        let this = self.as_mut().get_mut();
        let sz = buf.remaining();
        let read_buf = this.call_poll(cx, move |file| {
            let mut buf = vec![0; sz];
            let amt = file.read(&mut buf)?;
            buf.truncate(amt);
            std::io::Result::Ok(buf)
        });
        assert_eq!(sz, buf.remaining(), "poll_read called with changing sizes");
        buf.put_slice(&ready!(read_buf?));
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for FileAsync {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        use std::io::Write;

        // FIXME: don't always allocate
        let buf = buf.to_vec();

        let this = self.as_mut().get_mut();
        this.call_poll(cx, move |file| {
            file.write(&buf)
        })
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        use std::io::Write;

        let this = self.as_mut().get_mut();
        this.call_poll(cx, |file| file.flush())
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        ready!(self.as_mut().poll_flush(cx))?;
        Poll::Ready(Ok(()))
    }
}

pub struct DirIter(FileAsync);

impl DirIter {
    pub async fn close(self) {
        self.0.close().await
    }
}

impl futures::Stream for DirIter {
    type Item = Result<(PathBuf, ssh2::FileStat), ssh2::Error>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        loop {
            let res = ready!(this.0.call_poll(cx, |file| file.readdir()));
            match res {
                Err(ref e) if e.code() == ssh2::ErrorCode::Session(raw::LIBSSH2_ERROR_FILE) => {
                    return Poll::Ready(None)
                }
                // skip . and ..
                Ok((ref path, _)) if path == ".." || path == "." => continue,
                res => return Poll::Ready(Some(res)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_sync_types() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SessionAsync>();
        assert_send_sync::<SftpAsync>();
        assert_send_sync::<FileAsync>();
    }
}
