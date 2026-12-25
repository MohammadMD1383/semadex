//! 多客户端传输层（平台无关部分）。
//!
//! 每个编辑器窗口都通过 stdin/stdout 启动一个本程序。为了让所有窗口共享一份
//! 分析状态（尤其是 JDK 索引），独立的 daemon 进程在平台 IPC 端点（Unix 为
//! 用户私有 socket，Windows 为当前用户命名管道）上监听，各窗口进程只把自己
//! stdin/stdout 上的字节原样转发给这个端点（proxy）。
//!
//! 平台相关的连接、实例锁和进程脱离实现在 [`crate::platform`]；本模块只依赖
//! `Stream` / `Listener` trait，负责 LSP 帧到消息的转换和转发。

use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::Shutdown;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crossbeam_channel::{unbounded, Sender};
use lsp_server::Message;

use crate::platform::{Listener, Stream};

/// 客户端编号。0 是 stdio 上的主连接，平台 IPC 上的连接从 1 开始编号。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientId(pub u64);

/// 进入主循环的事件：转发的 LSP 消息，或某条连接已断开。
pub enum Inbound {
    /// 某条连接转发的 LSP 消息。
    Message(ClientId, Message),
    /// 某条连接已断开。
    Closed(ClientId),
}

/// 客户端编号到"发回该客户端"的通道的映射。
pub type ClientMap = Arc<Mutex<HashMap<ClientId, Sender<Message>>>>;

/// 在 daemon 里为每条 IPC 连接起接收线程，把消息汇入主循环。
pub fn spawn_accept(listener: Box<dyn Listener>, inbound: Sender<Inbound>, clients: ClientMap) {
    thread::spawn(move || {
        let mut next = ClientId(1);
        loop {
            let stream = match listener.accept() {
                Ok(stream) => stream,
                Err(err) => {
                    tracing::warn!("接受共享 daemon 连接失败: {err}");
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
            };
            let id = next;
            next.0 += 1;
            let inbound = inbound.clone();
            let clients = clients.clone();
            thread::spawn(move || socket_reader(stream, id, inbound, clients));
        }
    });
}

/// 一条 IPC 连接：写线程把发往该客户端的消息写回去，当前线程负责读。
fn socket_reader(
    stream: Box<dyn Stream>,
    id: ClientId,
    inbound: Sender<Inbound>,
    clients: ClientMap,
) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let write_half = stream;
    let (out_tx, out_rx) = unbounded::<Message>();
    clients.lock().unwrap().insert(id, out_tx);

    let writer = thread::spawn(move || {
        let mut writer = BufWriter::new(write_half);
        for message in out_rx {
            if message.write(&mut writer).is_err() {
                break;
            }
            if writer.flush().is_err() {
                break;
            }
        }
        let _ = writer.get_ref().shutdown(Shutdown::Write);
    });

    let mut reader = BufReader::new(read_half);
    while let Ok(Some(message)) = Message::read(&mut reader) {
        if inbound.send(Inbound::Message(id, message)).is_err() {
            break;
        }
    }
    let _ = reader.get_ref().shutdown(Shutdown::Read);
    let _ = inbound.send(Inbound::Closed(id));
    clients.lock().unwrap().remove(&id);
    let _ = writer.join();
}

/// proxy 模式：把 stdin/stdout 的字节原样接到 daemon 的 IPC 流上。
///
/// 不解析 LSP 帧：daemon 那一侧本来就是按帧读的，这里只搬字节。
pub fn run_proxy(stream: Box<dyn Stream>) -> anyhow::Result<()> {
    let mut socket_in = stream.try_clone()?;
    let socket_out = stream;

    let up = thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut locked = stdin.lock();
        let _ = std::io::copy(&mut locked, &mut socket_in);
        let _ = socket_in.shutdown(Shutdown::Write);
    });

    let down = thread::spawn(move || {
        let stdout = std::io::stdout();
        let mut locked = stdout.lock();
        let mut reader = BufReader::new(socket_out);
        let mut buf = [0u8; 65536];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => {
                    // daemon 关闭：proxy 已无用，直接退出（不能只 break，否则会卡在 up.join）
                    eprintln!("[proxy] daemon 连接关闭，proxy 退出");
                    std::process::exit(0);
                }
                Ok(n) => {
                    if locked.write_all(&buf[..n]).is_err() || locked.flush().is_err() {
                        std::process::exit(0);
                    }
                }
            }
        }
    });

    let _ = up.join();
    let _ = down.join();
    Ok(())
}
