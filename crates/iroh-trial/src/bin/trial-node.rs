//! TRIAL ONLY: a node that accepts or dials over one wire and prints what it measured.
#![expect(clippy::print_stdout, reason = "a trial tool reports on stdout")]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fabric_core::id::NodeId;
use fabric_net::identity::NodeIdentity;
use fabric_net::iroh::{IrohConnection, IrohTransport, Paths, Relay};
use fabric_net::quic::QuicTransport;
use fabric_net::tcp::TcpTlsTransport;
use fabric_net::tls::Trust;
use fabric_net::transport::{Connection, Transport};
use iroh_trial::{AnyError, arg, need};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug)]
struct Paired(Option<NodeId>);

impl Trust for Paired {
    fn is_paired(&self, node: NodeId) -> bool {
        self.0 == Some(node)
    }
}

/// Answers each stream's 8-byte count with that many bytes.
async fn serve(connection: Box<dyn Connection>) {
    println!("accepted wire={}", connection.kind());
    while let Ok(mut stream) = connection.next().await {
        tokio::spawn(async move {
            let mut ask = [0u8; 8];
            stream.read_exact(&mut ask).await?;
            let mut left = usize::try_from(u64::from_le_bytes(ask)).unwrap_or(0);
            let block = vec![7u8; 64 << 10];
            while left > 0 {
                let n = left.min(block.len());
                stream.write_all(block.get(..n).unwrap_or(&[])).await?;
                left -= n;
            }
            stream.shutdown().await
        });
    }
    println!("ended");
}

async fn fetch(connection: &dyn Connection, count: u64) -> Result<Duration, AnyError> {
    let started = Instant::now();
    let mut stream = connection.open().await?;
    stream.write_all(&count.to_le_bytes()).await?;
    let mut sink = vec![0u8; 256 << 10];
    let mut got = 0u64;
    loop {
        let n = stream.read(&mut sink).await?;
        if n == 0 {
            break;
        }
        got += n as u64;
    }
    if got == count {
        Ok(started.elapsed())
    } else {
        Err(format!("{got} of {count} bytes").into())
    }
}

fn path_of(iroh: Option<&IrohConnection>) -> String {
    iroh.map_or_else(|| "-".to_owned(), |c| c.path().0)
}

fn micros(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Pings every 50 ms for `seconds`, printing each path change and each stall.
async fn watch(connection: &dyn Connection, iroh: Option<&IrohConnection>, seconds: u64) {
    let started = Instant::now();
    let mut path = String::new();
    let mut last_ok = Instant::now();
    let mut rtts: Vec<f64> = Vec::new();
    while started.elapsed() < Duration::from_secs(seconds) {
        let now = path_of(iroh);
        if now != path {
            println!("t={:.2}s path={now}", started.elapsed().as_secs_f64());
            path = now;
            rtts.clear();
        }
        match tokio::time::timeout(Duration::from_secs(40), fetch(connection, 1)).await {
            Ok(Ok(took)) => {
                if last_ok.elapsed() > Duration::from_millis(500) {
                    println!(
                        "t={:.2}s answered after a gap of {:.2}s path={}",
                        started.elapsed().as_secs_f64(),
                        last_ok.elapsed().as_secs_f64(),
                        path_of(iroh)
                    );
                }
                last_ok = Instant::now();
                rtts.push(micros(took));
            }
            Ok(Err(err)) => {
                println!("t={:.2}s lost: {err}", started.elapsed().as_secs_f64());
                return;
            }
            Err(_) => {
                println!("t={:.2}s no answer in 40s", started.elapsed().as_secs_f64());
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rtts.sort_by(f64::total_cmp);
    println!(
        "watched {seconds}s path={path} pings={} p50={:.2}ms p99={:.2}ms",
        rtts.len(),
        rtts.get(rtts.len() / 2).copied().unwrap_or(0.0),
        rtts.get(rtts.len() * 99 / 100).copied().unwrap_or(0.0)
    );
}

/// The one connection a dial made: by iroh, or by one of the wires of today.
type Dialed = (Option<IrohConnection>, Option<Box<dyn Connection>>);

async fn dial(
    transport: &dyn Transport,
    iroh: Option<&IrohTransport>,
    peer: NodeId,
) -> Result<(), AnyError> {
    let addrs: Vec<SocketAddr> = arg("addr")
        .map(|a| a.split(',').map(str::parse).collect())
        .transpose()?
        .unwrap_or_default();
    let rounds: usize = arg("rounds").map_or(Ok(1), |r| r.parse())?;
    let mut connects = Vec::new();
    let mut kept: Option<Dialed> = None;
    for _ in 0..rounds {
        if let Some((a, b)) = kept.take() {
            if let Some(c) = a {
                c.close();
            }
            if let Some(c) = b {
                c.close();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let started = Instant::now();
        let pair = if let Some(iroh) = iroh {
            (Some(iroh.dial_iroh(peer, &addrs).await?), None)
        } else {
            let addr = *addrs.first().ok_or("--addr is missing")?;
            (None, Some(transport.connect(peer, addr).await?))
        };
        let connection: &dyn Connection = match &pair {
            (Some(c), _) => c,
            (None, Some(c)) => c.as_ref(),
            (None, None) => return Err("no connection".into()),
        };
        fetch(connection, 1).await?;
        connects.push(micros(started.elapsed()));
        kept = Some(pair);
    }
    connects.sort_by(f64::total_cmp);
    println!(
        "connect to first answer: rounds={rounds} p50={:.2}ms max={:.2}ms",
        connects.get(rounds / 2).copied().unwrap_or(0.0),
        connects.last().copied().unwrap_or(0.0)
    );
    let Some((as_iroh, plain)) = kept else {
        return Ok(());
    };
    let connection: &dyn Connection = match (&as_iroh, &plain) {
        (Some(c), _) => c,
        (None, Some(c)) => c.as_ref(),
        (None, None) => return Err("no connection".into()),
    };
    let seconds: u64 = arg("watch").map_or(Ok(3), |r| r.parse())?;
    watch(connection, as_iroh.as_ref(), seconds).await;
    if let Some(mib) = arg("mib") {
        let mib: u64 = mib.parse()?;
        let took = fetch(connection, mib << 20).await?;
        #[expect(clippy::cast_precision_loss, reason = "a printed rate")]
        let rate = mib as f64 / took.as_secs_f64();
        println!(
            "{mib} MiB at {rate:.0} MiB/s path={}",
            path_of(as_iroh.as_ref())
        );
    }
    if let Some(idle) = arg("idle") {
        println!("idle");
        tokio::time::sleep(Duration::from_secs(idle.parse()?)).await;
        println!("idle over path={}", path_of(as_iroh.as_ref()));
    }
    connection.close();
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), AnyError> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let identity = NodeIdentity::load_or_generate(Path::new(&need("key")?))?;
    let command = std::env::args().nth(1).unwrap_or_default();
    if command == "id" {
        println!("{}", identity.node_id());
        return Ok(());
    }
    let peer: Option<NodeId> = arg("peer").map(|p| p.parse()).transpose()?;
    let trust: Arc<dyn Trust> = Arc::new(Paired(peer));
    let bind: SocketAddr =
        arg("bind").map_or(Ok(SocketAddr::from(([0, 0, 0, 0], 0))), |b| b.parse())?;
    let relay = arg("relay")
        .map(|url| {
            Ok::<_, AnyError>(Relay {
                quic_port: arg("quic-port").map(|p| p.parse()).transpose()?,
                root: arg("root").map(std::fs::read).transpose()?,
                url,
            })
        })
        .transpose()?;
    let paths = if arg("paths").as_deref() == Some("relay") {
        Paths::RelayOnly
    } else {
        Paths::All
    };
    let mut iroh = None;
    let mut other: Option<Box<dyn Transport>> = None;
    match need("wire")?.as_str() {
        "quic" => other = Some(Box::new(QuicTransport::bind(&identity, trust, bind)?)),
        "tcp" => other = Some(Box::new(TcpTlsTransport::bind(&identity, trust, bind)?)),
        "iroh" => {
            let started = Instant::now();
            let bound = IrohTransport::bind(&identity, trust, bind, relay.as_ref(), paths).await?;
            println!("bound in {:.1}ms", micros(started.elapsed()));
            if relay.is_some() {
                match tokio::time::timeout(Duration::from_secs(10), bound.online()).await {
                    Ok(()) => println!("relay online in {:.1}ms", micros(started.elapsed())),
                    Err(_) => println!("relay not reached in 10s"),
                }
            }
            iroh = Some(bound);
        }
        wire => return Err(format!("no wire {wire}").into()),
    }
    let transport: &dyn Transport = match (&iroh, &other) {
        (Some(i), _) => i,
        (None, Some(o)) => o.as_ref(),
        (None, None) => return Err("no transport".into()),
    };
    println!("listening on {}", transport.local_addr()?);
    match command.as_str() {
        "listen" => loop {
            let connection = transport.accept().await?;
            tokio::spawn(serve(connection));
        },
        "dial" => dial(transport, iroh.as_ref(), peer.ok_or("--peer is missing")?).await,
        _ => Err("listen, dial or id".into()),
    }
}
