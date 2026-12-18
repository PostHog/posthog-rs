use rustls::NamedGroup;

#[test]
fn default_tls_provider_prefers_post_quantum_key_exchange() {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    assert_eq!(provider.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
}
