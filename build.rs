fn main() {
    #[cfg(feature = "grpc")]
    tonic_build::compile_protos("proto/payments.proto").expect("failed to compile payments.proto");

    #[cfg(feature = "game")]
    tonic_build::compile_protos("proto/game.proto").expect("failed to compile game.proto");
}
