//! `param_index.toml` parity: the text `__moose_param_index` renders now
//! must equal, byte for byte, the file the old proc-macro sidecar
//! aggregator wrote on main (stored as `fixtures/param_index.main.toml`).

#[test]
fn param_index_matches_main_sidecar_output() {
    let expected = include_str!("../fixtures/param_index.main.toml").replace("\r\n", "\n");
    let actual =
        moose_params::param_index_toml::<moose_example_gain::GainParams>().replace("\r\n", "\n");
    assert_eq!(actual, expected);
}
