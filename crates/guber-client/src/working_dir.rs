//! (Currently very minimal) population of the working directory for a job
use std::{path::{Path, PathBuf}, sync::Arc};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use guber_wire::job_req::DirContents;
use ssh2::Session;
use tokio::task::JoinSet;

use crate::ssh2_async::{SessionAsync, SftpAsync};



pub async fn populate_dir(dest: &Path, contents: &[DirContents]) -> Result<()> {
    if !contents.is_empty() {
        log::debug!("downloading {} directories", contents.len());
    }
    let mut js = tokio::task::JoinSet::<Result<()>>::new();

    let dest = Arc::from(dest);
    for contents in contents.iter().cloned() {
        let dest = Arc::clone(&dest);
        js.spawn(populate_dir_single(dest, contents));
    }

    while let Some(res) = js.join_next().await {
        res??
    }
    if !contents.is_empty() {
        log::debug!("successfully downloaded {} directories", contents.len());
    }
    Ok(())
}

async fn populate_dir_single(dest: Arc<Path>, contents: DirContents) -> Result<()> {
    let dest = dest.join(&contents.name);
    tokio::fs::create_dir_all(&dest).await.with_context(move || format!("failed to create {}", Path::new(&contents.name).display()))?;

    if let Some(src) = contents.src.strip_prefix("sftp://") {
        return download_sftp_dir(&dest, src).await.context("failed to download directory through sftp")
    } else {
        bail!("can't handle src {:?}", contents.src)
    }

}


async fn download_sftp_dir(dest: &Path, src: &str) -> Result<()> {
    let (user, src) = src.split_once('@').map_or((None, src), |(user, rem)| (Some(user), rem));
    let (host, path) = src.split_once('/').context("sftp missing leading path sep")?;
    // FIXME: can't specify port
    let mut host_addr = if let Ok(host_addr) = host.parse::<std::net::SocketAddr>() {
        host_addr
    } else if let Ok(host_ip) = host.parse::<std::net::IpAddr>() {
        (host_ip, 22).into()
    } else {
        // TODO: do I have special "DNS" for other hosts?
        // FIXME: I don't know the first thing about DNS
        tokio::net::lookup_host(host).await
            .with_context(|| format!("could not resolve {host:?}"))?
            .next().with_context(|| format!("found no hosts for {host:?}"))?
    };

    if host_addr.port() == 0 {
        // Do I want a default?
        host_addr.set_port(22);
    }
    let sess = Session::new().context("failed to create ssh2 session")?;
    // log::info!("downloading sftp directory from {host} ({host_addr})");
    let stream = tokio::net::TcpStream::connect(host_addr).await.with_context(|| format!("failed to connect to {host_addr:?}"))?;
    let stream = stream.into_std().expect("convert stream to std");
    let mut sess = SessionAsync::new(sess, stream).context("failed to init async session")?;
    // sess.trace(ssh2::TraceFlags::all());

    sess.handshake().await.context("handshake failed")?;


    // this really isn't optional
    let Some(username) = user else { bail!("no username") };


    tokio::fs::create_dir_all(dest).await.context("couldn't create destination directory")?;

    // let methods = sess.userauth_list(username).await.context("failed to get auth methods")?;
    // log::debug!("Auth methods: {methods}");

    // For reasons beyond me, libssh2 fails userauth_hostbased_file fails unconditionally for
    // ed25519 keys. The hostkey method which claims to "construct a signature from an array of
    // vectors" unconditionally fails if said array has more than one vector, which it always
    // will have when called from libssh2_userauth_hostbased_fromfile. Now, I don't know if I'm
    // doing things wrong but uhhh...
    //
    // Since hostbased auth is entirely undocumented I'm not sure if it's something I should
    // report. I'll be honest I have no clue what I'm doing with it, it seems like pubkey_file
    // was what I was looking for anyway.

    // FIXME: don't hardcode!
    let privatekey = std::env::home_dir().unwrap().join(".ssh/id_ed25519");
    sess.userauth_pubkey_file(username, None, &privatekey).await
        .with_context(|| format!("userauth_pubkey_file({username:?}, None, {privatekey:?})"))?;


    let sess = Arc::new(sess);


    let sftp = Arc::clone(&sess).sftp().await.map(Arc::new).context("init sftp")?;

    let remote_root: Arc<PathBuf> = Arc::new(PathBuf::from(path));
    sftp_copy_dir(Arc::clone(&sftp), remote_root, dest.into()).await.context("failed to copy back all data")?;

    let mut silent_sess_unique_error = false;
    if let Ok(sftp) = Arc::try_unwrap(sftp) {
        sftp.shutdown().await;
    } else {
        silent_sess_unique_error = true;
        log::error!("BUG: sftp handle is not unqiue")
    }

    if let Ok(sess) = Arc::try_unwrap(sess) {
        sess.disconnect().await;
    } else if !silent_sess_unique_error {
        log::error!("BUG: session handle is not unqiue")
    }

    Ok(())
}



async fn sftp_copy_dir(sftp: Arc<SftpAsync>, remote_root: Arc<PathBuf>, dest: PathBuf) -> Result<()> {
    // log::trace!("copying {}/* -> {}/", remote_root.display(), dest.display());
    // for whatever reason, this does appear to be necessary
    fn create_sftp_copy_dir(sftp: Arc<SftpAsync>, remote_root: Arc<PathBuf>, dest: PathBuf) -> impl Future<Output = Result<()>> + Send {
        sftp_copy_dir(sftp, remote_root, dest)
    }

    let mut dir = sftp.readdir(&*remote_root).await.with_context(|| format!("readdir({remote_root:?})"))?;
    let mut js = JoinSet::new();
    let mut num_errors = 0;
    while let Some(next) = dir.next().await {
        match next {
            Ok((filename, stat)) if stat.is_dir() => {
                let dest = dest.join(&filename);
                tokio::fs::create_dir(&dest).await.with_context(|| format!("failed to create local dir {}", dest.display()))?;
                let mut remote_root = Arc::clone(&remote_root);
                let sftp = Arc::clone(&sftp);
                js.spawn(async move { 
                    let remote_root_mod = Arc::make_mut(&mut remote_root);
                    remote_root_mod.push(&filename);
                    create_sftp_copy_dir(sftp, remote_root, dest).await
                });
                // js.join_next().await.transpose()?.transpose()?;
            },
            Ok((filename, stat)) if stat.is_file() => {
                let dest = dest.join(&filename);
                let sftp = Arc::clone(&sftp);
                let mut remote_root = Arc::clone(&remote_root);
                js.spawn(async move {
                    let fullpath = Arc::make_mut(&mut remote_root);
                    fullpath.push(&filename);
                    log::trace!("sftp cp {} -> {}", fullpath.display(), dest.display());
                    let mut file = sftp.open(&*fullpath).await.with_context(|| format!("failed to open sftp file {}", fullpath.display()))?;
                    let mut dest = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&dest).await.with_context(|| format!("failed to create new local file {}", dest.display()))?;
                    tokio::io::copy(&mut file, &mut dest).await.with_context(|| format!("failed to download sftp file {}", fullpath.display()))?;
                    file.close().await;
                    Ok(())
                });
                // js.join_next().await.transpose()?.transpose()?;
            },
            Ok((filename, stat)) => {
                log::error!("Don't know how to handle {filename:?} with {stat:?}");
            },
            Err(e) => {
                num_errors += 1;
                log::error!("Couldn't read dir entry: {e}");
                if num_errors > 10 {
                    log::error!("Too many errors reading dir, giving up");
                    break;
                }
            }
        }
    }
    dir.close().await;

    while let Some(next) = js.join_next().await {
        next??
    }
    Ok(())
}
