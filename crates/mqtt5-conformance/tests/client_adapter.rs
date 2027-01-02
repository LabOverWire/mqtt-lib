#![cfg(feature = "inprocess-fixture")]

use mqtt5_conformance::client_adapter::ExternalClientSut;
use mqtt5_conformance::client_sut::{inprocess_client, ClientSutHandle};
use mqtt5_conformance::registry::{TestKind, CONFORMANCE_TESTS};
use std::sync::Arc;

const ADAPTER: &str = env!("CARGO_BIN_EXE_mqtt5-conformance-client-adapter");

async fn adapter_sut() -> ClientSutHandle {
    match ExternalClientSut::start(ADAPTER).await {
        Ok(sut) => sut,
        Err(error) => panic!("adapter did not start: {}", error.0),
    }
}

#[tokio::test]
async fn adapter_reports_the_name_and_capabilities_of_the_mqtt5_client() {
    let sut = adapter_sut().await;
    let inprocess = inprocess_client();
    assert_eq!(sut.name(), inprocess.name());
    assert_eq!(
        sut.capabilities().supported,
        inprocess.capabilities().supported
    );
}

#[tokio::test]
async fn a_program_that_cannot_start_is_an_error() {
    let started = ExternalClientSut::start("/nonexistent/mqtt5-client-adapter").await;
    assert!(started.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_client_test_passes_through_the_mqtt5_adapter() {
    let sut = adapter_sut().await;
    let capabilities = sut.capabilities();
    let mut ran = 0;
    let mut failures = Vec::new();
    for test in CONFORMANCE_TESTS {
        let TestKind::Client { requires, runner } = test.kind else {
            continue;
        };
        if !requires
            .iter()
            .all(|requirement| requirement.matches(&capabilities))
        {
            continue;
        }
        ran += 1;
        if let Err(error) = tokio::spawn(runner(Arc::clone(&sut))).await {
            failures.push(format!("{}::{}: {error}", test.module_path, test.name));
        }
    }
    assert!(ran > 0, "no client test ran");
    assert!(
        failures.is_empty(),
        "{} of {ran} failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
