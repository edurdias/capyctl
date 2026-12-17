fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Ubuntu 22.04 ships protoc 3.12.4, which requires this flag for proto3
    // `optional` fields; newer protoc releases accept it as a no-op.
    tonic_build::configure()
        .protoc_arg("--experimental_allow_proto3_optional")
        .compile_protos(
            &["proto/keystone/management/v1/management.proto"],
            &["proto"],
        )?;
    Ok(())
}
