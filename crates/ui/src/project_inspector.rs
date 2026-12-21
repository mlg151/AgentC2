use leptos::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFileEntryView {
    pub path: String,
    pub kind: String,
    pub exists: bool,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub redacted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInspectResultView {
    pub host_id: String,
    pub project: String,
    pub files: Vec<ProjectFileEntryView>,
}

#[component]
pub fn project_inspector_panel(
    files: ReadSignal<Vec<ProjectFileEntryView>>,
    selected_path: ReadSignal<Option<String>>,
    on_select: Callback<String>,
) -> impl IntoView {
    view! {
        <section class="project-inspector-panel" aria-label="Project Inspector">
            <ul class="project-inspector-list">
                {move || {
                    let current = selected_path.get();
                    files
                        .get()
                        .into_iter()
                        .map(|file| {
                            let path = file.path.clone();
                            let click_path = path.clone();
                            let is_selected = current.as_deref() == Some(path.as_str());
                            let badge = if file.redacted { " [redacted]" } else { "" };
                            view! {
                                <li class="project-inspector-item" data-selected=is_selected>
                                    <button
                                        type="button"
                                        on:click=move |_| on_select.run(click_path.clone())
                                    >
                                        {format!("{}{}", path, badge)}
                                    </button>
                                </li>
                            }
                        })
                        .collect_view()
                }}
            </ul>
        </section>
    }
}
