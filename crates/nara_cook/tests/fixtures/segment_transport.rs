struct StaticGet {
    root: std::path::PathBuf,
    requests: Arc<Mutex<Vec<SegmentId>>>,
}

impl SegmentTransport for StaticGet {
    fn get(
        &self,
        get: SegmentGet,
        sink: SegmentSink,
    ) -> Result<Box<dyn Send + Sync>, SegmentError> {
        self.requests.lock().unwrap().push(get.segment);
        let bytes = fs::read(self.root.join(get.relative_url)).unwrap();
        sink.response(SegmentHttpResponse::Full)?;
        for chunk in bytes.chunks(get.max_chunk_bytes.min(13)) {
            sink.push(chunk)?;
        }
        sink.complete(Ok(()));
        Ok(Box::new(()))
    }
}

fn ready<T>(future: impl std::future::Future<Output = T>) -> T {
    use std::task::{Context, Poll, Waker};
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("fixture transports all chunks synchronously"),
    }
}
