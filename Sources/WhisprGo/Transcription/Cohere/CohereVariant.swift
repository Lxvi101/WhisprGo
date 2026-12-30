import FluidAudio
import Foundation

/// A Core ML conversion of Cohere Transcribe 2.0, pinned to an exact Hugging
/// Face revision with every file verified by SHA-256.
struct CohereVariant: Hashable, Sendable {
    let repository: String
    let revision: String
    /// The precision folder inside the repository.
    let folder: String
    let model: CohereAsrConfig.Model
    let files: [RemoteModelFile]

    private init(
        repository: String,
        revision: String,
        folder: String,
        model: CohereAsrConfig.Model,
        files: [(path: String, bytes: Int64, sha256: String)]
    ) {
        self.repository = repository
        self.revision = revision
        self.folder = folder
        self.model = model
        self.files = files.map {
            .huggingFace(
                repository,
                revision: revision,
                source: "\(folder)/\($0.path)",
                path: $0.path,
                bytes: $0.bytes,
                sha256: $0.sha256
            )
        }
    }

    /// The word timestamp files are left out: dictation has no use for them.
    /// 450M parameters, INT8.
    static let nano = CohereVariant(
        repository: "FluidInference/cohere-transcribe-2.0-nano-coreml",
        revision: "e7abe35295a4d6e7cea3d8c81655f7223f10b31f",
        folder: "q8",
        model: .transcribe2Nano,
        files: [
            ("cohere_encoder_v3.mlmodelc/analytics/coremldata.bin", 243, "c467108ec9242bedfdc18019cd433fd7af1aeaeee579b1ca7282f7cb78cc0287"),
            ("cohere_encoder_v3.mlmodelc/coremldata.bin", 758, "a8a91233101c67e7cf5b20651960075b78cb84ddfefe5ddcbf2ff364c1505192"),
            ("cohere_encoder_v3.mlmodelc/metadata.json", 3_600, "35483b73da322692e7900ed793e8aa8430a89da6bc436f021fee4d32a2e4a5ab"),
            ("cohere_encoder_v3.mlmodelc/model.mil", 1_276_775, "f3e39a468d1056b3aaab655dc1d4a56fc51052c50f5ca75c647e4e72e7b1461a"),
            ("cohere_encoder_v3.mlmodelc/weights/weight.bin", 359_977_728, "6c7432dab450c7ada136c3b7efaceaac68cbddfba32c0cf664b07e79c8229475"),
            ("cohere_cross_kv.mlmodelc/analytics/coremldata.bin", 243, "d0a57fa09e967b8dc6cf4c7eee3f18573851e5fad59f88ec8d9342c87e544393"),
            ("cohere_cross_kv.mlmodelc/coremldata.bin", 708, "31d91870cebca71a254aaac74d610a9bfb5255a69e35314b0c4acaf1979fdf56"),
            ("cohere_cross_kv.mlmodelc/metadata.json", 4_245, "1a6b24a3e0a9061e104950c7cb67f4aba648f8318973b8477b7ed9abc6392bff"),
            ("cohere_cross_kv.mlmodelc/model.mil", 22_127, "3da561cffc85ae35d080fd3183a937de2d68f98b15a1b5904d47cc5bb928ed9f"),
            ("cohere_cross_kv.mlmodelc/weights/weight.bin", 16_781_184, "9bb78b81803bcbf2e4d194dfebf2e84a96359fc56d94404bab3a80b661d328d7"),
            ("cohere_decoder_cache_external_v5_int8.mlmodelc/analytics/coremldata.bin", 243, "d2db31cba9f1bce69328b494634b0e600c0d3edd6839821d4a143357711fafd3"),
            ("cohere_decoder_cache_external_v5_int8.mlmodelc/coremldata.bin", 1_351, "a9135d4ea66cc3b0458b91426fd82e574e973ce25ffeb974c14db90043fe8725"),
            ("cohere_decoder_cache_external_v5_int8.mlmodelc/metadata.json", 11_006, "2b476dae224f26b5ce2b997e81d6426283435165667e347132ac453c19870395"),
            ("cohere_decoder_cache_external_v5_int8.mlmodelc/model.mil", 186_523, "96d840cbd1117078d602cf2b6015b641f9369322c4acd78f0f2d3f693aed0f86"),
            ("cohere_decoder_cache_external_v5_int8.mlmodelc/weights/weight.bin", 75_859_328, "1151b9245a6a68e1fd2479805e6032943ba20e9903d53ec54442602010cf728b"),
            ("vocab.json", 322_131, "43439bf10b6818ed8df748a119abd0c8bd8d4d783baf5fa470d3a16903311076"),
        ]
    )
}
