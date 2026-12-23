//! The echo server on monoio: a task and a buffer for each connection.

use memslab_uring_bench::{SIZE, address, argument, stay_on};
use monoio::{
  IoUringDriver, RuntimeBuilder,
  io::{AsyncReadRent, AsyncWriteRentExt},
  net::{TcpListener, TcpStream},
};

async fn echo(mut stream: TcpStream) -> std::io::Result<()> {
  stream.set_nodelay(true)?;
  let mut buf: Vec<u8> = Vec::with_capacity(SIZE);
  let mut result;
  loop {
    (result, buf) = stream.read(buf).await;
    if result? == 0 {
      return Ok(());
    }
    (result, buf) = stream.write_all(buf).await;
    result?;
    buf.clear();
  }
}

fn main() {
  stay_on(argument(2));
  let runtime = RuntimeBuilder::<IoUringDriver>::new().build();
  runtime.expect("a runtime").block_on(async {
    let listener = TcpListener::bind(address()).expect("a free port");
    loop {
      let (stream, _) = listener.accept().await.expect("a connection");
      monoio::spawn(echo(stream));
    }
  });
}
