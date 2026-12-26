//! Local, opt-in transports for the same pinned SSH peer and console instance.
use super::*;
use std::{net::IpAddr, num::NonZeroU16, path::PathBuf, sync::Mutex, time::Instant};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    address: IpAddr,
    direct_port: NonZeroU16,
    proxy_port: NonZeroU16,
    socks_port: NonZeroU16,
}

impl Profile {
    fn command(&self, base: &[String], proxy: Option<&std::path::Path>) -> Vec<String> {
        let mut argv = base.to_owned();
        // Override only the carrier. Keep -F, HostKeyAlias, identity, account,
        // strict host checking and the original -W destination intact.
        let (port, command) = match proxy {
            None => (self.direct_port, "none".into()),
            Some(program) => (
                self.proxy_port,
                format!(
                    "\"{}\" -5 -S 127.0.0.1:{} %h %p",
                    program
                        .to_string_lossy()
                        .replace('\\', "/")
                        .replace('%', "%%"),
                    self.socks_port
                ),
            ),
        };
        argv.splice(
            1..1,
            [
                "-o".into(),
                format!("HostName={}", self.address),
                "-p".into(),
                port.to_string(),
                "-o".into(),
                format!("ProxyCommand={command}"),
            ],
        );
        argv
    }
}

fn git_connect() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    ["ProgramFiles", "ProgramW6432"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|root| PathBuf::from(root).join("Git/mingw64/bin/connect.exe"))
        .find(|p| p.is_file() && !p.to_string_lossy().contains(['"', '\n', '\r']))
}

struct Choice {
    index: usize,
    latency: Vec<Option<u64>>,
    lanes: Vec<[Option<u64>; 2]>,
    last_use: Instant,
}
impl Choice {
    fn lane_sample(&mut self, n: usize, ms: Option<u64>) {
        let route = n / 2;
        self.lanes[route][n % 2] = ms;
        let fastest = self.lanes[route].iter().flatten().copied().min();
        self.sample(route, fastest);
    }

    fn sample(&mut self, index: usize, ms: Option<u64>) {
        self.latency[index] = ms;
        let best = self
            .latency
            .iter()
            .enumerate()
            .filter_map(|(i, t)| Some(((*t)?, i)))
            .min();
        if let Some((cost, i)) = best {
            if self.latency[self.index].is_none_or(|old| cost + 15 < old && cost * 10 < old * 9) {
                self.index = i;
            }
        } else {
            self.index = 0
        }
    }
}

type Sender = hyper::client::conn::http1::SendRequest<Body>;

struct Lane {
    index: usize,
    sender: tokio::sync::Mutex<Option<Sender>>,
}
pub(super) struct Pool {
    streams: Vec<HttpClient>,
    pub(super) stream_slots: Arc<Semaphore>,
    names: Vec<&'static str>,
    lanes: Vec<Lane>,
    pub(super) ordinary: HttpClient,
    choice: Mutex<Choice>,
}

impl Pool {
    pub(super) fn start(worker: &Worker) -> Arc<Self> {
        let mut configs = vec![("mesh", worker.config.clone())];
        if let Transport::Paired { profile, argv } = &worker.config.transport {
            if let Some(p) = std::fs::read(profile)
                .ok()
                .and_then(|b| serde_json::from_slice::<Profile>(&b).ok())
            {
                let mut add = |name, program| {
                    let transport = Transport::Command {
                        argv: p.command(argv, program),
                    };
                    configs.push((
                        name,
                        Arc::new(Config {
                            transport,
                            ..worker.config.as_ref().clone()
                        }),
                    ));
                };
                add("direct", None);
                if let Some(program) = git_connect() {
                    add("proxy", Some(program.as_path()))
                }
            }
        }
        let choice = Mutex::new(Choice {
            index: 0,
            latency: vec![None; configs.len()],
            lanes: vec![[None; 2]; configs.len()],
            last_use: Instant::now(),
        });
        let lanes = if configs.len() > 1 {
            (0..2 * configs.len())
                .map(|n| Lane {
                    index: n / 2,
                    sender: tokio::sync::Mutex::new(None),
                })
                .collect()
        } else {
            vec![]
        };
        let pool = Arc::new(Self {
            streams: configs.iter().map(|(_,cfg)|worker.client(cfg.clone())).collect(),
            stream_slots: Arc::new(Semaphore::new(8)),
            lanes,
            choice,
            ordinary: worker.client(worker.config.clone()),
            names: configs.iter().map(|x| x.0).collect(),
        });
        for (n, lane) in pool.lanes.iter().enumerate() {
            let mut stop = worker.stop.clone();
            let connector = Connector {
                config: configs[lane.index].1.clone(),
                tls: worker.tls.clone(),
                leaf: worker.leaf.clone(),
                slots: Arc::new(Semaphore::new(1)),
                stop: stop.clone(),
            };
            let pool = pool.clone();
            tokio::spawn(async move {
                if *stop.borrow() {
                    return;
                }
                tokio::select! {_=stop.changed()=>{},_=pool.maintain(n,connector)=>{}}
            });
        }
        pool
    }
    pub(super) fn enabled(&self) -> bool {
        !self.lanes.is_empty()
    }
    pub(super) fn stream_clients(&self) -> Vec<(usize, HttpClient)> {
        let choice = self.choice.lock().unwrap();
        let mut clients: Vec<_> = self.streams.iter().cloned().enumerate().collect();
        clients.sort_by_key(|(i, _)| (*i != choice.index, choice.latency[*i].is_none(), choice.latency[*i]));
        clients
    }
    pub(super) fn failed_upgrade(&self, route: usize) {
        let mut choice = self.choice.lock().unwrap();
        choice.lanes[route] = [None; 2];
        choice.sample(route, None);
    }
    pub(super) fn touch(&self) {
        self.choice.lock().unwrap().last_use = Instant::now();
    }

    // Only take fully authenticated, idle connections. Never let Hyper start an
    // SSH handshake for an individual key when a different route is available.
    async fn checkout(&self) -> (usize, tokio::sync::MutexGuard<'_, Option<Sender>>) {
        loop {
            {
                let c = self.choice.lock().unwrap();
                let best = self
                    .lanes
                    .iter()
                    .enumerate()
                    .filter_map(|(n, lane)| {
                        let slot = lane.sender.try_lock().ok()?;
                        if !slot.as_ref()?.is_ready() {
                            return None;
                        }
                        Some((n, slot))
                    })
                    .min_by_key(|(n, _)| {
                        let i = *n / 2;
                        (c.latency[i].is_none(), i != c.index, c.latency[i])
                    });
                if let Some(result) = best {
                    return result;
                }
            }
            tokio::time::sleep(Duration::from_millis(12)).await;
        }
    }

    pub(super) async fn terminal(&self, mut request: Request<Body>, path: &str) -> Reply {
        let Ok((n, mut slot)) = timeout(Duration::from_secs(12), self.checkout()).await else {
            return reject(503, "终端通道尚未就绪，本次输入未发送。");
        };
        *request.uri_mut() = path.parse().unwrap();
        // Take ownership until the body is complete. Cancellation drops this
        // connection instead of putting an ambiguous request back into service.
        let mut sender = slot.take().unwrap();
        let started = Instant::now();
        let send = async {
            let response = sender.send_request(request).await?;
            let (mut parts, body) = response.into_parts();
            strip_hop_headers(&mut parts.headers);
            parts.headers.insert(
                "x-weviar-route",
                hyper::header::HeaderValue::from_static(self.names[n / 2]),
            );
            let bytes = http_body_util::Limited::new(body, 16 * 1024 * 1024)
                .collect()
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .to_bytes();
            Ok::<Reply, anyhow::Error>(Response::from_parts(
                parts,
                Full::new(bytes)
                    .map_err(|never| match never {})
                    .boxed_unsync(),
            ))
        };
        match timeout(Duration::from_secs(90), send).await {
            Ok(Ok(response)) => {
                let elapsed = started.elapsed().as_millis() as u64;
                self.choice.lock().unwrap().lane_sample(n, Some(elapsed));
                *slot = Some(sender);
                response
            }
            _ => {
                self.choice.lock().unwrap().lane_sample(n, None);
                reject(502, "终端连接中断，请核对画面，不要重复发送。")
            }
        }
    }

    async fn maintain(&self, n: usize, connector: Connector) {
        let lane = &self.lanes[n];
        let cfg = &connector.config;
        let mut checked = None::<Instant>;
        loop {
            let active = self.choice.lock().unwrap().last_use.elapsed() < Duration::from_secs(75);
            let mut slot = lane.sender.lock().await;
            if !active {
                slot.take();
                self.choice.lock().unwrap().lane_sample(n, None);
                checked = None;
            } else if slot.as_ref().is_none_or(Sender::is_closed)
                || checked.is_none_or(|at| at.elapsed() > Duration::from_secs(24))
            {
                let test = async {
                    let mut sender = match slot.take().filter(|s| !s.is_closed()) {
                        Some(sender) => sender,
                        None => {
                            let stream = connector.clone().open().await?;
                            let (sender, connection) =
                                hyper::client::conn::http1::handshake(stream).await?;
                            hyper::rt::Executor::execute(
                                &ScopedExecutor(connector.stop.clone()),
                                async move {
                                    let _ = connection.await;
                                },
                            );
                            sender
                        }
                    };
                    let request = Request::builder()
                        .uri("/health")
                        .header("Host", format!("127.0.0.1:{}", cfg.descriptor.port))
                        .header("x-wevia-console", &cfg.descriptor.credential)
                        .body(
                            Full::new(Bytes::new())
                                .map_err(|never| match never {})
                                .boxed_unsync(),
                        )?;
                    let start = Instant::now();
                    let response = sender.send_request(request).await?;
                    ensure!(response.status() == 200, "控制台未就绪");
                    http_body_util::Limited::new(response.into_body(), 65536)
                        .collect()
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    sender.ready().await?;
                    Ok::<_, anyhow::Error>((sender, start.elapsed().as_millis() as u64))
                };
                if let Ok(Ok((sender, ms))) = timeout(Duration::from_secs(14), test).await {
                    self.choice.lock().unwrap().lane_sample(n, Some(ms));
                    *slot = Some(sender);
                    checked = Some(Instant::now());
                } else {
                    self.choice.lock().unwrap().lane_sample(n, None);
                    drop(slot);
                    tokio::time::sleep(Duration::from_secs(6)).await;
                    continue;
                }
            }
            drop(slot);
            tokio::time::sleep(Duration::from_millis(400 + n as u64 * 50)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn choose_faster_route_without_flapping_or_replaying() {
        let mut c = Choice {
            index: 0,
            latency: vec![None; 3],
            lanes: vec![[None; 2]; 3],
            last_use: Instant::now(),
        };
        c.sample(0, Some(260));
        c.sample(1, Some(130));
        c.sample(2, Some(121));
        assert_eq!(c.index, 1);
        c.sample(2, Some(90));
        assert_eq!(c.index, 2);
        c.sample(2, None);
        assert_eq!(c.index, 1);
        c.sample(1, None);
        assert_eq!(c.index, 0);
        c.lane_sample(2, Some(55));
        c.lane_sample(3, Some(65));
        c.lane_sample(2, None);
        assert_eq!(c.index, 1);
        c.lane_sample(3, None);
        assert_eq!(c.index, 0);
        c.lane_sample(3, Some(45));
        assert_eq!(c.index, 1);
    }
    #[test]
    fn overrides_only_ssh_carrier() {
        let p: Profile = serde_json::from_str(
            r#"{"address":"192.0.2.1","direct_port":22,"proxy_port":443,"socks_port":7890}"#,
        )
        .unwrap();
        let base = [
            "ssh",
            "-F",
            "member.conf",
            "-o",
            "StrictHostKeyChecking=yes",
            "-T",
            "-W",
            "127.0.0.1:1234",
            "peer",
        ]
        .map(String::from);
        for program in [None, Some(std::path::Path::new("Git tools/connect.exe"))] {
            let cmd = p.command(&base, program);
            assert!(cmd.ends_with(&base[1..]));
            assert_eq!(cmd[4], if program.is_some() { "443" } else { "22" });
            assert_eq!(cmd[6].contains("127.0.0.1:7890"), program.is_some());
        }
    }
}
