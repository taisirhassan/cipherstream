use cipherstream::file_transfer::{
    DataReply, DataRequest, MessageCodec,
    types::{CHUNK_SIZE, DATA_PROTOCOL},
};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use futures::{executor::block_on, io::Cursor};
use libp2p::{StreamProtocol, request_response::Codec};
use std::hint::black_box;

fn bench_chunk_roundtrip(c: &mut Criterion) {
    let protocol = StreamProtocol::new(DATA_PROTOCOL);
    let mut codec = MessageCodec::<DataRequest, DataReply>::default();
    let reply = DataReply::Data(vec![0x55; CHUNK_SIZE]);

    let mut group = c.benchmark_group("codec");
    group.throughput(Throughput::Bytes(CHUNK_SIZE as u64));
    group.bench_function("chunk_roundtrip", |b| {
        b.iter(|| {
            block_on(async {
                let mut io = Cursor::new(Vec::new());
                let reply = reply.clone();
                codec
                    .write_response(&protocol, &mut io, reply)
                    .await
                    .unwrap();
                io.set_position(0);
                black_box(codec.read_response(&protocol, &mut io).await.unwrap());
            });
        })
    });
    group.finish();
}

criterion_group!(benches, bench_chunk_roundtrip);
criterion_main!(benches);
