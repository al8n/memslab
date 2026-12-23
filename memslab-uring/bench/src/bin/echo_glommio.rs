//! The echo server on glommio: a task and a buffer for each connection.

use futures_lite::{AsyncReadExt, AsyncWriteExt};
use glommio::{
  LocalExecutorBuilder, Placement,
  net::{TcpListener, TcpStream},
};
use memslab_uring_bench::{SIZE, address, argument};

async fn echo(mut stream: TcpStream) -> std::io::Result<()> {
  stream.set_nodelay(true)?;
  let mut buf = vec![0_u8; SIZE];
  loop {
    let read = stream.read(&mut buf).await?;
    if read == 0 {
      return Ok(());
    }
    stream.write_all(&buf[..read]).await?;
  }
}

fn main() {
  let placement = Placement::Fixed(argument(2));
  let executor = LocalExecutorBuilder::new(placement).spawn(|| async {
    let listener = TcpListener::bind(address()).expect("a free port");
    loop {
      let stream = listener.accept().await.expect("a connection");
      glommio::spawn_local(echo(stream)).detach();
    }
  });
  let _ = executor.expect("an executor").join();
}
