import {
  addDirToList,
  removeDirFromList,
  refreshConflicts,
  refreshDevices,
  refreshFolders,
  syncEmptyStates,
} from './components.js';
import { clearInlineError, requestApi } from './api_feedback.js';

const el_dir_form = document.getElementById("add-dir-form");
const el_dir_list = document.getElementById("dir-list");
const el_remove_dialog = document.getElementById("remove-dir-dialog");
const el_remove_dir_name = document.getElementById("remove-dir-name");
const el_confirm_remove_btn = document.getElementById("confirm-remove-btn");
const el_home_path_form = document.getElementById("home-path-form");
const el_conflict_list = document.getElementById("conflict-list");
const el_add_dir_error = document.getElementById("add-dir-error");
const el_remove_dir_error = document.getElementById("remove-dir-error");
const el_home_path_error = document.getElementById("home-path-error");

syncEmptyStates();
refreshDevices();

el_dir_form.addEventListener("submit", async (e) => {
  e.preventDefault();

  const data = new FormData(el_dir_form);
  const dir_name = String(data.get("dir-name") ?? "").trim();
  const submitBtn = el_dir_form.querySelector('button[type="submit"]');
  submitBtn.disabled = true;

  const result = await requestApi(`/api/folders`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ name: dir_name }),
  }, {
    expectedStatus: 201,
    inlineError: el_add_dir_error,
    statusMessages: {
      400: "Choose a single folder name that does not start with a dot.",
      500: "Could not create the folder.",
    },
  });

  submitBtn.disabled = false;

  if (result.ok) {
    const created = await result.response.json();
    addDirToList({ id: created.id, name: dir_name }, el_dir_list);
    el_dir_form.closest("dialog").close();
    el_dir_form.reset();
  }
});

el_dir_list.addEventListener("click", async (e) => {
  const removeBtn = e.target.closest(".remove-dir-btn");
  if (removeBtn) {
    const dir_el = removeBtn.closest("details");
    const dir_id = dir_el?.id?.replace(/^dir-/, "") ?? null;
    const dir_name = dir_el?.dataset?.name ?? dir_id;

    if (dir_id) {
      await delete_dir(dir_id, dir_name);
    }
    return;
  }

  const localBtn = e.target.closest(".repo-local-btn");
  if (localBtn) {
    const dir_el = localBtn.closest("details");
    const dir_id = dir_el?.id?.replace(/^dir-/, "") ?? null;
    const path = localBtn.dataset.path;
    const local = localBtn.dataset.local === "true";
    if (!dir_id || !path) return;

    localBtn.disabled = true;
    const result = await requestApi(
      `/api/folders/${encodeURIComponent(dir_id)}/worktrees/local`,
      {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ path, local }),
      },
      {
        expectedStatus: 200,
        statusMessages: {
          400: "This worktree cannot change.",
          404: "This folder is gone.",
          500: "Could not update the worktree.",
        },
      },
    );
    localBtn.disabled = false;

    if (result.ok) {
      await refreshFolders();
    }
  }
});

async function delete_dir(dir_id, dir_name) {
  el_remove_dir_name.textContent = dir_name;
  clearInlineError(el_remove_dir_error);
  el_remove_dialog.showModal();

  el_confirm_remove_btn.onclick = async () => {
    el_confirm_remove_btn.disabled = true;
    const result = await requestApi(
      `/api/folders/${encodeURIComponent(dir_id)}`,
      {
        method: "DELETE",
      },
      {
        expectedStatus: 204,
        inlineError: el_remove_dir_error,
        statusMessages: {
          404: "This folder is already gone.",
          500: "Could not stop syncing this folder.",
        },
      },
    );
    el_confirm_remove_btn.disabled = false;

    if (result.ok) {
      removeDirFromList(dir_id);
      el_remove_dialog.close();
    }
  };
}

el_home_path_form.addEventListener("submit", async (e) => {
  e.preventDefault();

  const data = new FormData(el_home_path_form);
  const home_path = String(data.get("home-path") ?? "").trim();
  const submitBtn = el_home_path_form.querySelector('button[type="submit"]');
  submitBtn.disabled = true;

  const result = await requestApi(
    `/api/settings`,
    {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ home_path }),
    },
    {
      expectedStatus: 200,
      inlineError: el_home_path_error,
      statusMessages: {
        400: "Choose an existing directory path.",
        500: "Could not change the home directory.",
      },
    },
  );

  submitBtn.disabled = false;

  if (result.ok) {
    el_home_path_form.closest("dialog").close();
    await refreshFolders();
  }
});

el_conflict_list?.addEventListener("click", async (e) => {
  const mineBtn = e.target.closest(".keep-mine-btn");
  const theirsBtn = e.target.closest(".use-theirs-btn");
  const btn = mineBtn || theirsBtn;
  if (!btn) return;

  const copy_path = btn.dataset.conflict;
  const folder_id = btn.dataset.folder;
  if (!copy_path || !folder_id) return;

  const action = mineBtn ? "keep-mine" : "keep-theirs";
  btn.disabled = true;

  const result = await requestApi(
    `/api/conflicts/resolve`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ folder_id, copy_path, action }),
    },
    {
      expectedStatus: 204,
      statusMessages: {
        400: "This conflict cannot be resolved.",
        404: "This conflict has already been resolved.",
        500: "Could not resolve the conflict.",
      },
    },
  );

  if (result.ok) {
    await refreshConflicts();
  }

  btn.disabled = false;
});

refreshFolders();
refreshConflicts();
