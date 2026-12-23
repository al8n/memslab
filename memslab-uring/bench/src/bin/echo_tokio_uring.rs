//! The echo server on tokio-uring: a task and a buffer for each connection.

use memslab_uring_bench::{SIZE, address, argument, stay_on};
use tokio_uring::{
  buf::BoundedBuf,
  net::{TcpListener, TcpStream},
};

async fn echo(stream: TcpStream) -> std::io::Result<()> {
  stream.set_nodelay(true)?;
  let mut buf = vec![0_u8; SIZE];
  loop {
    let (read, back) = stream.read(buf).await;
    let read = read?;
    if read == 0 {
      return Ok(());
    }
    let (written, back) = stream.write_all(back.slice(..read)).await;
    written?;
    buf = back.into_inner();
  }
}

fn main() {
  stay_on(argument(2));
  tokio_uring::start(async {
    let listener = TcpListener::bind(address()).expect("a free port");
    loop {
      let (stream, _) = listener.accept().await.expect("a connection");
      tokio_uring::spawn(echo(stream));
    }
  });
}
