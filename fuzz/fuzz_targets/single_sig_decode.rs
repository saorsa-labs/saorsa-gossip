#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut framed = b"\xffSGSS\x01".to_vec();
    framed.extend_from_slice(data);
    let mut hinted = b"\xffSGPH\x01\x02".to_vec();
    hinted.extend_from_slice(&framed);
    for input in [data, &framed[..], &hinted[..]] {
        let _ = saorsa_gossip_pubsub::inspect_message_header(input);
        let _ = saorsa_gossip_pubsub::peek_message_kind(input);
    }
});
