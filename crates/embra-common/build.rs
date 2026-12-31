fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proto_files = &[
        "../../proto/common.proto",
        "../../proto/trust.proto",
        "../../proto/brain.proto",
        "../../proto/apid.proto",
        "../../proto/swarm.proto",
        "../../proto/qnm_v1.proto",
    ];

    let includes = &["../../proto"];

    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        // Seldom there, and inline it would make every change a watcher
        // of the swarm service is told of as large as the largest.
        .boxed(".embra.swarm.ThisMachine.judgment")
        .compile_protos(proto_files, includes)?;

    // Re-run if any proto file changes
    for proto in proto_files {
        println!("cargo:rerun-if-changed={}", proto);
    }

    Ok(())
}
