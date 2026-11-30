//! Page order and section-scoped validation for the connection settings
//! wizard. The old single modal mixed the model fields with four worker
//! sections and one save button; the wizard shows model → each worker →
//! summary, and a page only ever fails for its own fields.
//!
//! Pure state on purpose: the order and the validation rules are testable
//! without an egui context.
use agentranch::connection_settings::{ConfiguredWorker, ModelSettings};

pub const MODEL_COPY: &str = "请检查模型服务地址（https:// 开头）、API key 和默认模型";
pub const WORKER_COPY: &str = "请检查 Worker IP（IPv4）、账号和密码";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Model,
    /// Index into the configured worker list at render time.
    Worker(usize),
    Summary,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Wizard {
    step: usize,
}

impl Wizard {
    pub fn new() -> Self {
        Self { step: 0 }
    }

    /// Model first, then one page per worker, then the summary that owns the
    /// final save and connect action.
    pub fn pages(worker_count: usize) -> Vec<Page> {
        let mut pages = Vec::with_capacity(worker_count + 2);
        pages.push(Page::Model);
        pages.extend((0..worker_count).map(Page::Worker));
        pages.push(Page::Summary);
        pages
    }

    pub fn step(&self) -> usize {
        self.step
    }

    /// The current page, clamped when workers were removed while a worker
    /// page was open.
    pub fn page(&self, worker_count: usize) -> Page {
        let pages = Self::pages(worker_count);
        pages[self.step.min(pages.len() - 1)]
    }

    pub fn next(&mut self, worker_count: usize) -> bool {
        if self.step + 1 < worker_count + 2 {
            self.step += 1;
            true
        } else {
            false
        }
    }

    pub fn back(&mut self) -> bool {
        if self.step > 0 {
            self.step -= 1;
            true
        } else {
            false
        }
    }

    pub fn clamp(&mut self, worker_count: usize) {
        self.step = self.step.min(worker_count + 1);
    }
}

/// Validates only the page's own section. `Page::Summary` adds no field rules:
/// the final save re-runs the full [`agentranch::connection_settings::ConnectionSettings::validate`].
pub fn validate_page(
    page: Page,
    model: &ModelSettings,
    workers: &[ConfiguredWorker],
) -> Result<(), &'static str> {
    match page {
        Page::Model => {
            if model.validate_shape() {
                Ok(())
            } else {
                Err(MODEL_COPY)
            }
        }
        Page::Worker(index) => match workers.get(index) {
            Some(worker) if worker.validate_shape() => Ok(()),
            Some(_) => Err(WORKER_COPY),
            None => Err("Worker 页面已失效，请关闭后重新打开设置"),
        },
        Page::Summary => Ok(()),
    }
}

