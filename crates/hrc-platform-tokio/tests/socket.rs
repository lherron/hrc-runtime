use hrc_platform_tokio::{LocalListener, LocalStream};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{Duration, timeout},
};
#[tokio::test]
async fn concurrent_cancel_and_half_close() {
    let path = std::env::temp_dir().join(format!("hrc-{}.sock", std::process::id()));
    let listener = LocalListener::bind(&path).unwrap();
    let short = Duration::from_millis(30);
    assert!(timeout(short, listener.accept()).await.is_err());
    let mut tasks = tokio::task::JoinSet::new();
    for id in 0..64u8 {
        let path = path.clone();
        tasks.spawn(async move {
            let mut client = LocalStream::connect(path).await.unwrap();
            client.write_u8(id).await.unwrap();
            client.shutdown().await.unwrap();
            assert_eq!(client.read_u8().await.unwrap(), id);
        });
    }
    timeout(Duration::from_secs(15), async {
        for _ in 0..64 {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            peer.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes.len(), 1);
            peer.write_all(&bytes).await.unwrap();
        }
        while let Some(task) = tasks.join_next().await {
            task.unwrap();
        }
        let (client, peer) = tokio::join!(LocalStream::connect(&path), listener.accept());
        let mut client = client.unwrap();
        let (mut peer, _) = peer.unwrap();
        assert!(timeout(short, peer.read_u8()).await.is_err());
        let block = vec![7; 65536];
        let mut written = 0;
        assert!(
            timeout(short, async {
                loop {
                    written += client.write(&block).await.unwrap();
                }
            })
            .await
            .is_err()
        );
        assert!(written > 0);
        client.shutdown().await.unwrap();
        let mut received = Vec::new();
        peer.read_to_end(&mut received).await.unwrap();
        assert_eq!(received.len(), written);
        assert!(received.iter().all(|b| *b == 7));
    })
    .await
    .unwrap();
    drop(listener);
    std::fs::remove_file(path).unwrap();
}
