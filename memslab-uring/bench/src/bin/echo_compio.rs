//! The echo server on compio: a task and a buffer for each connection.

use compio::{
  BufResult,
  buf::{IntoInner, IoBuf},
  io::{AsyncRead, AsyncWriteExt},
  net::{TcpListener, TcpStream},
  runtime::Runtime,
};
use memslab_uring_bench::{SIZE, address, argument, stay_on};

async fn echo(mut stream: TcpStream) -> std::io::Result<()> {
  stream.set_nodelay(true)?;
  let mut buf: Vec<u8> = Vec::with_capacity(SIZE);
  loop {
    let BufResult(read, back) = stream.read(buf).await;
    let read = read?;
    if read == 0 {
      return Ok(());
    }
    let BufResult(written, back) = stream.write_all(back.slice(..read)).await;
    written?;
    buf = back.into_inner();
    buf.clear();
  }
}

fn main() {
  stay_on(argument(2));
  Runtime::new().expect("a runtime").block_on(async {
    let listener = TcpListener::bind(address()).await.expect("a free port");
    loop {
      let (stream, _) = listener.accept().await.expect("a connection");
      compio::runtime::spawn(echo(stream)).detach();
    }
  });
}
