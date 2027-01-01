//! Minimal OpenSSH agent protocol helpers (draft-miller-ssh-agent): framing, the relay
//! allowlist, and just enough parsing to route identities and signatures by key blob.

use std::io;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const SSH_AGENT_FAILURE: u8 = 5;
pub const SSH_AGENT_SUCCESS: u8 = 6;
pub const SSH_AGENTC_REQUEST_IDENTITIES: u8 = 11;
pub const SSH_AGENT_IDENTITIES_ANSWER: u8 = 12;
pub const SSH_AGENTC_SIGN_REQUEST: u8 = 13;
pub const SSH_AGENT_SIGN_RESPONSE: u8 = 14;
pub const SSH_AGENTC_EXTENSION: u8 = 27;

pub const EXT_SESSION_BIND: &str = "session-bind@openssh.com";
pub const EXT_QUERY: &str = "query";

/// Upper bound for a single agent message (OpenSSH itself caps at 256 KiB).
pub const MAX_AGENT_MSG: usize = 256 * 1024;

pub fn failure() -> Vec<u8> {
    vec![SSH_AGENT_FAILURE]
}

pub fn success() -> Vec<u8> {
    vec![SSH_AGENT_SUCCESS]
}

pub fn msg_type(msg: &[u8]) -> Option<u8> {
    msg.first().copied()
}

/// Message types a provider may forward to its real agent on behalf of a remote consumer.
/// Everything else (add/remove/lock keys, unknown extensions, …) is answered with FAILURE.
pub fn is_relay_allowed(msg: &[u8]) -> bool {
    match msg_type(msg) {
        Some(SSH_AGENTC_REQUEST_IDENTITIES) => msg.len() == 1,
        Some(SSH_AGENTC_SIGN_REQUEST) => sign_request_key_blob(msg).is_some(),
        Some(SSH_AGENTC_EXTENSION) => {
            matches!(
                extension_name(msg).as_deref(),
                Some(EXT_SESSION_BIND | EXT_QUERY)
            )
        }
        _ => false,
    }
}

fn read_string(buf: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let len_bytes = buf.get(*pos..*pos + 4)?;
    let len = u32::from_be_bytes(len_bytes.try_into().ok()?) as usize;
    let start = *pos + 4;
    let data = buf.get(start..start.checked_add(len)?)?;
    *pos = start + len;
    Some(data.to_vec())
}

fn put_string(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

pub fn extension_name(msg: &[u8]) -> Option<String> {
    if msg_type(msg)? != SSH_AGENTC_EXTENSION {
        return None;
    }
    let mut pos = 1;
    String::from_utf8(read_string(msg, &mut pos)?).ok()
}

pub fn sign_request_key_blob(msg: &[u8]) -> Option<Vec<u8>> {
    if msg_type(msg)? != SSH_AGENTC_SIGN_REQUEST {
        return None;
    }
    let mut pos = 1;
    let blob = read_string(msg, &mut pos)?;
    let _data = read_string(msg, &mut pos)?;
    msg.get(pos..pos + 4)?;
    Some(blob)
}

/// One identity from an IDENTITIES_ANSWER: `(key_blob, comment)`.
pub type Identity = (Vec<u8>, Vec<u8>);

pub fn parse_identities_answer(msg: &[u8]) -> Option<Vec<Identity>> {
    if msg_type(msg)? != SSH_AGENT_IDENTITIES_ANSWER {
        return None;
    }
    let count = u32::from_be_bytes(msg.get(1..5)?.try_into().ok()?) as usize;
    let mut pos = 5;
    let mut out = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        let blob = read_string(msg, &mut pos)?;
        let comment = read_string(msg, &mut pos)?;
        out.push((blob, comment));
    }
    Some(out)
}

pub fn build_identities_answer(ids: &[Identity]) -> Vec<u8> {
    let mut out = vec![SSH_AGENT_IDENTITIES_ANSWER];
    out.extend_from_slice(&(ids.len() as u32).to_be_bytes());
    for (blob, comment) in ids {
        put_string(&mut out, blob);
        put_string(&mut out, comment);
    }
    out
}

/// Read one length-prefixed agent message. `Ok(None)` on clean EOF.
pub async fn read_msg<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    read_body(r, len).await.map(Some)
}

async fn read_body<R: AsyncRead + Unpin>(r: &mut R, len: [u8; 4]) -> io::Result<Vec<u8>> {
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_AGENT_MSG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ssh agent message length",
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(buf)
}

/// [`read_msg`] for untrusted local clients: at most `idle` waiting for a frame to start, then
/// at most `frame` for the rest of it (a client stalling mid-frame cannot pin the connection).
pub async fn read_msg_timed<R: AsyncRead + Unpin>(
    r: &mut R,
    idle: Duration,
    frame: Duration,
) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    let n = tokio::time::timeout(idle, r.read(&mut len[..1]))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "ssh agent client idle"))??;
    if n == 0 {
        return Ok(None);
    }
    tokio::time::timeout(frame, async {
        r.read_exact(&mut len[1..]).await?;
        read_body(r, len).await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "ssh agent frame stalled"))?
    .map(Some)
}

pub async fn write_msg<W: AsyncWrite + Unpin>(w: &mut W, msg: &[u8]) -> io::Result<()> {
    if msg.len() > MAX_AGENT_MSG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ssh agent message too large",
        ));
    }
    let mut out = Vec::with_capacity(msg.len() + 4);
    out.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    out.extend_from_slice(msg);
    w.write_all(&out).await?;
    w.flush().await
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign_req(blob: &[u8]) -> Vec<u8> {
        let mut m = vec![SSH_AGENTC_SIGN_REQUEST];
        put_string(&mut m, blob);
        put_string(&mut m, b"data");
        m.extend_from_slice(&0u32.to_be_bytes());
        m
    }

    fn ext(name: &str) -> Vec<u8> {
        let mut m = vec![SSH_AGENTC_EXTENSION];
        put_string(&mut m, name.as_bytes());
        m
    }

    #[test]
    fn allowlist_only_admits_identities_sign_and_session_bind_or_query() {
        assert!(is_relay_allowed(&[SSH_AGENTC_REQUEST_IDENTITIES]));
        assert!(is_relay_allowed(&sign_req(b"blob")));
        assert!(is_relay_allowed(&ext(EXT_SESSION_BIND)));
        assert!(is_relay_allowed(&ext(EXT_QUERY)));
        // add identity (17), remove (18), remove all (19), lock (22), add constrained (25).
        for t in [17u8, 18, 19, 22, 23, 25, 26] {
            assert!(
                !is_relay_allowed(&[t, 0, 0, 0, 0]),
                "type {t} must be denied"
            );
        }
        assert!(!is_relay_allowed(&ext(
            "restrict-destination-v00@openssh.com"
        )));
        assert!(!is_relay_allowed(&[SSH_AGENTC_SIGN_REQUEST, 0, 0]));
        assert!(!is_relay_allowed(&[]));
    }

    #[test]
    fn identities_answer_roundtrips() {
        let ids = vec![
            (b"k1".to_vec(), b"c1".to_vec()),
            (b"k2".to_vec(), Vec::new()),
        ];
        let msg = build_identities_answer(&ids);
        assert_eq!(parse_identities_answer(&msg), Some(ids));
        assert_eq!(
            sign_request_key_blob(&sign_req(b"k9")),
            Some(b"k9".to_vec())
        );
    }

    #[test]
    fn base64_matches_openssh_encoding() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    const LONG: Duration = Duration::from_secs(30);
    const SHORT: Duration = Duration::from_millis(150);

    #[tokio::test]
    async fn timed_read_bounds_idle_wait_and_mid_frame_stalls_separately() {
        // Idle: nothing arrives → TimedOut after `idle` even though `frame` is long.
        let (_tx, mut rx) = tokio::io::duplex(64);
        let err = read_msg_timed(&mut rx, SHORT, LONG).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        // Half a frame then silence → TimedOut after `frame` even though `idle` is long.
        let (mut tx, mut rx) = tokio::io::duplex(64);
        tx.write_all(&[0, 0, 0, 8, SSH_AGENTC_REQUEST_IDENTITIES])
            .await
            .unwrap();
        let started = tokio::time::Instant::now();
        let err =
            tokio::time::timeout(Duration::from_secs(5), read_msg_timed(&mut rx, LONG, SHORT))
                .await
                .expect("stalled frame must not wait for the idle timeout")
                .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));

        // A complete frame and a clean EOF still read normally.
        let (mut tx, mut rx) = tokio::io::duplex(64);
        tx.write_all(&[0, 0, 0, 1, SSH_AGENTC_REQUEST_IDENTITIES])
            .await
            .unwrap();
        drop(tx);
        assert_eq!(
            read_msg_timed(&mut rx, SHORT, SHORT).await.unwrap(),
            Some(vec![SSH_AGENTC_REQUEST_IDENTITIES])
        );
        assert_eq!(read_msg_timed(&mut rx, SHORT, SHORT).await.unwrap(), None);
    }

    #[tokio::test]
    async fn frames_above_256_kib_are_refused_on_both_read_and_write() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        tx.write_all(&((MAX_AGENT_MSG + 1) as u32).to_be_bytes())
            .await
            .unwrap();
        let err = read_msg_timed(&mut rx, LONG, LONG).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let mut sink = Vec::new();
        let err = write_msg(&mut sink, &vec![0u8; MAX_AGENT_MSG + 1])
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(sink.is_empty(), "nothing of an oversized reply is written");
        write_msg(&mut sink, &vec![0u8; MAX_AGENT_MSG])
            .await
            .unwrap();
        assert_eq!(sink.len(), MAX_AGENT_MSG + 4);
    }
}
