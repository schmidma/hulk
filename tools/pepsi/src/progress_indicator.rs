use std::{
    borrow::Cow,
    fmt::{Debug, Display},
    time::Duration,
};

use atty::Stream;
use color_eyre::{Report, Result, eyre::ensure, owo_colors::OwoColorize};
use futures_util::{Future, StreamExt, stream::FuturesUnordered};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

pub struct ProgressIndicator {
    multi_progress: MultiProgress,
    default_style: ProgressStyle,
    success_style: ProgressStyle,
    error_style: ProgressStyle,
}

pub trait TaskMessage {
    fn message(&self) -> Option<String>;

    fn inline(&self) -> bool {
        false
    }
}

pub struct InlineMessage(pub String);

impl TaskMessage for InlineMessage {
    fn message(&self) -> Option<String> {
        Some(self.0.clone())
    }

    fn inline(&self) -> bool {
        true
    }
}

impl<T> TaskMessage for &T
where
    T: TaskMessage,
{
    fn message(&self) -> Option<String> {
        (*self).message()
    }

    fn inline(&self) -> bool {
        (*self).inline()
    }
}

impl TaskMessage for &str {
    fn message(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        Some(String::from(*self))
    }
}

impl TaskMessage for String {
    fn message(&self) -> Option<String> {
        self.as_str().message()
    }
}

impl TaskMessage for () {
    fn message(&self) -> Option<String> {
        None
    }
}

impl ProgressIndicator {
    pub fn new() -> Self {
        Self {
            multi_progress: MultiProgress::new(),
            default_style: ProgressStyle::with_template("{prefix:.bold.dim} {spinner} {msg}")
                .unwrap()
                // The last char is ignored as it provides a final state
                .tick_chars("⠏⠋⠙⠹⢸⣰⣠⣄⣆⡇ "),
            success_style: ProgressStyle::with_template("{prefix:.bold.dim} {msg}").unwrap(),
            error_style: ProgressStyle::with_template("{prefix:.bold.dim} {msg}").unwrap(),
        }
    }

    pub fn task(&self, prefix: impl Display, tick: bool) -> Task {
        let spinner = ProgressBar::new_spinner()
            .with_style(self.default_style.clone())
            .with_prefix(format!("[{prefix}]"));
        let progress = self.multi_progress.add(spinner);
        if tick {
            progress.enable_steady_tick(Duration::from_millis(100));
        } else {
            progress.set_style(self.success_style.clone());
            progress.set_message("");
            progress.set_style(self.default_style.clone());
        }
        Task {
            progress,
            success_style: self.success_style.clone(),
            error_style: self.error_style.clone(),
        }
    }

    pub async fn map_tasks<T, F, M>(
        &self,
        items: impl IntoIterator<Item = T>,
        message: impl Into<Cow<'static, str>> + Clone,
        task: impl Fn(T, ProgressBar) -> F,
    ) where
        T: ToString,
        F: Future<Output = Result<M>>,
        M: TaskMessage,
    {
        let _ = self.try_map_tasks(items, message, task).await;
    }

    /// Display each outcome without cancelling other jobs when one fails.
    pub async fn try_map_tasks<T, F, M>(
        &self,
        items: impl IntoIterator<Item = T>,
        message: impl Into<Cow<'static, str>> + Clone,
        task: impl Fn(T, ProgressBar) -> F,
    ) -> Result<()>
    where
        T: ToString,
        F: Future<Output = Result<M>>,
        M: TaskMessage,
    {
        let mut tasks = items
            .into_iter()
            .map(|item| (self.task(item.to_string(), true), item))
            .map(|(progress, item)| {
                progress.enable_steady_tick();
                progress.set_message(message.clone());
                let future = task(item, progress.progress.clone());
                async move {
                    let result = future.await;
                    progress.finish_with(result.as_ref());
                    result.is_err()
                }
            })
            .collect::<FuturesUnordered<_>>();
        let total = tasks.len();
        let mut failures = 0;
        while let Some(failed) = tasks.next().await {
            failures += usize::from(failed);
        }
        ensure!(failures == 0, "{failures} of {total} tasks failed");
        Ok(())
    }
}

pub struct Task {
    pub progress: ProgressBar,
    success_style: ProgressStyle,
    error_style: ProgressStyle,
}

impl Task {
    pub fn enable_steady_tick(&self) {
        self.progress.enable_steady_tick(Duration::from_millis(100));
    }

    pub fn set_message(&self, message: impl Into<Cow<'static, str>>) {
        if atty::is(Stream::Stdout) {
            self.progress.set_message(message)
        } else {
            eprintln!("{} {}", self.progress.prefix(), message.into());
        }
    }

    pub fn finish_with_success(&self, message: impl TaskMessage) {
        self.progress.set_style(self.success_style.clone());
        let icon = "✔".green();
        let separator = if message.inline() { " " } else { "\n" };
        let message = message.message().map_or_else(
            || icon.to_string(),
            |message| format!("{icon}{separator}{message}"),
        );

        if atty::is(Stream::Stdout) {
            self.progress.finish_with_message(message);
        } else {
            eprintln!("{} {}", self.progress.prefix(), message);
        }
    }

    pub fn finish_with_error(&self, report: &impl Debug) {
        self.progress.set_style(self.error_style.clone());
        let message = format!("{}{report:?}", "✗".red());

        if atty::is(Stream::Stdout) {
            self.progress.finish_with_message(message);
        } else {
            eprintln!("{} {}", self.progress.prefix(), message);
        }
    }

    pub fn finish_with(&self, result: Result<&impl TaskMessage, &Report>) {
        match result {
            Ok(message) => self.finish_with_success(message),
            Err(report) => self.finish_with_error(report),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[tokio::test]
    async fn failing_task_does_not_cancel_other_jobs() {
        let completed = &Cell::new(false);
        let failure = ProgressIndicator::new()
            .try_map_tasks([false, true], "Working...", |succeeds, _| async move {
                ensure!(succeeds, "test failure");
                tokio::task::yield_now().await;
                completed.set(true);
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(completed.get());
        assert_eq!(failure.to_string(), "1 of 2 tasks failed");
    }
}
