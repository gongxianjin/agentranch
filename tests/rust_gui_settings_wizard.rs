//! Settings wizard (T7/U1). The single "connection settings" modal confused
//! model fields with four worker sections and saved them in one shot; the
//! wizard shows one page at a time (model, then each worker, then a summary).
//! Page validation is section-scoped: a page never fails because of a field
//! that lives on another page.
#[path = "../src/desktop/mod.rs"]
mod desktop;

use agentranch::connection_settings::{ConfiguredWorker, ModelSettings, WorkerRole};
use desktop::settings_wizard::{Page, Wizard, validate_page};

fn model() -> ModelSettings {
    ModelSettings {
        base_url: "https://boapi.uno:18317".into(),
        api_key: "token-value".into(),
        model: "gpt-6.1-sol".into(),
    }
}

fn worker(role: WorkerRole, host: &str) -> ConfiguredWorker {
    ConfiguredWorker {
        id: format!("worker-{}", role.as_str()),
        role,
        host: host.into(),
        username: "root".into(),
        password: "secret".into(),
    }
}

#[test]
fn pages_are_model_then_one_page_per_worker_then_summary() {
    assert_eq!(Wizard::pages(0), vec![Page::Model, Page::Summary]);
    assert_eq!(
        Wizard::pages(2),
        vec![Page::Model, Page::Worker(0), Page::Worker(1), Page::Summary]
    );
    assert_eq!(Wizard::pages(4).len(), 6);
}

#[test]
fn navigation_never_leaves_the_page_list() {
    let mut wizard = Wizard::new();
    assert_eq!(wizard.page(1), Page::Model);
    assert!(!wizard.back(), "the model page is the first page");
    assert_eq!(wizard.step(), 0);
    assert!(wizard.next(1));
    assert_eq!(wizard.page(1), Page::Worker(0));
    assert!(wizard.next(1));
    assert_eq!(wizard.page(1), Page::Summary);
    assert!(!wizard.next(1), "the summary is the last page");
    assert_eq!(wizard.step(), 2);
}

#[test]
fn removing_a_page_clamps_the_step_to_the_last_page() {
    let mut wizard = Wizard::new();
    assert!(wizard.next(2));
    assert!(wizard.next(2));
    assert_eq!(wizard.page(2), Page::Worker(1));
    // A worker was removed while its page was open: the step now points past
    // the end and must clamp instead of panicking.
    assert_eq!(wizard.page(1), Page::Summary);
    assert_eq!(wizard.page(0), Page::Summary);
    wizard.clamp(1);
    assert_eq!(wizard.step(), 2);
}

#[test]
fn model_page_validates_only_model_fields() {
    // Workers are empty: the model page still passes on its own.
    assert!(validate_page(Page::Model, &model(), &[]).is_ok());
    let mut empty = model();
    empty.api_key.clear();
    let error = validate_page(Page::Model, &empty, &[]).unwrap_err();
    assert!(error.contains("API key"), "{error}");
    let mut not_https = model();
    not_https.base_url = "http://plain.example".into();
    assert!(validate_page(Page::Model, &not_https, &[]).is_err());
}

#[test]
fn worker_page_validates_only_that_worker() {
    let workers = vec![worker(WorkerRole::Split, "192.168.1.20")];
    // The model section is empty; the worker page still passes on its own.
    let empty_model = ModelSettings { base_url: String::new(), api_key: String::new(), model: String::new() };
    assert!(validate_page(Page::Worker(0), &empty_model, &workers).is_ok());
    let mut bad = workers.clone();
    bad[0].host = "not-an-ip".into();
    let error = validate_page(Page::Worker(0), &empty_model, &bad).unwrap_err();
    assert!(error.contains("IP"), "{error}");
    // A missing worker index is a programming error, reported as unusable
    // rather than silently succeeding.
    assert!(validate_page(Page::Worker(3), &empty_model, &workers).is_err());
}

#[test]
fn summary_page_adds_no_field_validation_of_its_own() {
    let empty_model = ModelSettings { base_url: String::new(), api_key: String::new(), model: String::new() };
    assert!(validate_page(Page::Summary, &empty_model, &[]).is_ok());
}

#[test]
fn section_validators_match_the_full_settings_validator() {
    // The wizard reuses the same field rules as the file validator, so a page
    // that passes here cannot fail for its own fields at save time.
    assert!(model().validate_shape());
    let mut broken = model();
    broken.model.clear();
    assert!(!broken.validate_shape());
    let ok_worker = worker(WorkerRole::Develop, "10.0.0.5");
    assert!(ok_worker.validate_shape());
    let mut no_password = ok_worker.clone();
    no_password.password.clear();
    assert!(!no_password.validate_shape());
    let mut bad_id = ok_worker.clone();
    bad_id.id = "worker role".into();
    assert!(!bad_id.validate_shape(), "ids are ASCII alnum, - _ . only");
}
