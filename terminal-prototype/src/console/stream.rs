//! Browser WebSocket to one pinned, authenticated dashboard connection.
//! No generic tunnel: only the fixed terminal protocol can be upgraded.
use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_websockets::{Limits, Message, ServerBuilder};

const PROTOCOL: &str = "weviar-cc-v1";

pub(super) fn upgrade(request: Request<Incoming>, worker: &Worker, pool: Arc<routes::Pool>) -> Reply {
    let h = request.headers();
    let field = |name: &str| h.get(name).and_then(|v|v.to_str().ok()).unwrap_or("");
    let key = field("sec-websocket-key");
    if request.method()!=hyper::Method::GET || field("origin")!=worker.url ||
        !field("upgrade").eq_ignore_ascii_case("websocket") ||
        !field("connection").split(',').any(|s|s.trim().eq_ignore_ascii_case("upgrade")) ||
        field("sec-websocket-version")!="13" || !matches!(STANDARD.decode(key),Ok(v) if v.len()==16)
        || h.contains_key("transfer-encoding") || h.contains_key("content-length") {
        return reject(400,"无效的终端连接");
    }
    let Ok(slot)=pool.stream_slots.clone().try_acquire_owned() else{return reject(503,"终端连接已满")};
    // RFC 6455 section 4.2.2.
    let challenge=format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let accept=STANDARD.encode(ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY,challenge.as_bytes()));
    let browser=hyper::upgrade::on(request);
    let config=worker.config.clone();
    hyper::rt::Executor::execute(&ScopedExecutor(worker.stop.clone()),async move {
        let _slot=slot;
        let _=relay(browser,pool,config).await;
    });
    Response::builder().status(101).header("connection","Upgrade").header("upgrade","websocket")
        .header("sec-websocket-accept",accept)
        .body(Full::new(Bytes::new()).map_err(|never|match never{}).boxed_unsync()).unwrap()
}

#[derive(Deserialize)]
struct Hello { id:String, session:String, terminal:String, csrf:String }

async fn relay(browser:hyper::upgrade::OnUpgrade,pool:Arc<routes::Pool>,config:Arc<Config>)->Result<()> {
    let mut ws=ServerBuilder::new().limits(Limits::default().max_payload_len(Some(65536)))
        .serve(TokioIo::new(browser.await?));
    let first=timeout(Duration::from_secs(8),ws.next()).await?.context("closed")??;
    let hello:Hello=serde_json::from_str(first.as_text().context("hello")?)?;
    let host=format!("127.0.0.1:{}",config.descriptor.port);
    let body=serde_json::to_vec(&serde_json::json!({"id":hello.id,"session":hello.session,"terminal":hello.terminal}))?;
    pool.touch();
    // Only the upgrade handshake can be retried. Do not consume any key frames
    // until the authenticated upstream has been selected once and for all.
    let mut selected = None;
    for (route, client) in pool.stream_clients() {
        let handshake = async {
            let request=Request::post(format!("https://{host}/api/cc-stream"))
                .header("host",&host).header("origin",format!("https://{host}"))
                .header("x-wevia-console",&config.descriptor.credential).header("x-workspace-token",&hello.csrf)
                .header("connection","Upgrade").header("upgrade",PROTOCOL)
                .header("content-type","application/json").header("content-length",body.len())
                .body(Full::new(Bytes::from(body.clone())).map_err(|never|match never{}).boxed_unsync())?;
            let response = client.request(request).await?;
            ensure!(response.status()==101 && response.headers().get("upgrade").is_some_and(|v|v==PROTOCOL),"upgrade");
            Ok::<_, anyhow::Error>(hyper::upgrade::on(response).await?)
        };
        if let Ok(Ok(stream)) = timeout(Duration::from_secs(15), handshake).await {
            selected = Some(stream);
            break;
        }
        pool.failed_upgrade(route);
    }
    let upstream=TokioIo::new(selected.context("没有可用的终端线路")?);
    let (rx,mut tx)=tokio::io::split(upstream);
    let (mut sink,mut source)=ws.split();
    let input=async {
        while let Some(msg)=source.next().await {
            let msg=msg?;
            if msg.is_close(){break}
            if msg.is_ping()||msg.is_pong(){continue}
            let text=msg.as_text().context("text")?;
            ensure!(!text.contains(['\r','\n']),"frame");
            let mut packet=text.as_bytes().to_vec();
            packet.push(b'\n');
            tx.write_all(&packet).await?;
            tx.flush().await?;
        }
        Ok::<_,anyhow::Error>(())
    };
    let output=async {
        use tokio::io::AsyncReadExt;
        let mut reader=BufReader::new(rx);
        loop {
            let mut line=String::new();
            let mut bounded=(&mut reader).take(8*1024*1024);
            timeout(Duration::from_secs(35),bounded.read_line(&mut line)).await??;
            ensure!(line.ends_with('\n'),"incomplete");
            timeout(Duration::from_secs(10),sink.send(Message::text(line))).await??;
        }
        #[allow(unreachable_code)]
        Ok::<_,anyhow::Error>(())
    };
    tokio::select! {result=input=>result,result=output=>result}
}
