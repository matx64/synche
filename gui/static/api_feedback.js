const NETWORK_ERROR_MESSAGE = "Could not reach Synche.";
const DEFAULT_ERROR_MESSAGE = "Request failed.";
const TOAST_TIMEOUT_MS = 5000;
const MAX_TOASTS = 4;

export const SIGN_IN_NEEDED = "synche-sign-in-needed";

const DEFAULT_STATUS_MESSAGES = {
  400: "The request was not valid.",
  401: "Sign in, then try again.",
  404: "The item was not found.",
  409: "The requested change conflicts with the current state.",
  500: "Synche hit an internal error.",
};

function expectedStatuses(expectedStatus) {
  if (expectedStatus == null) {
    return null;
  }

  return Array.isArray(expectedStatus) ? expectedStatus : [expectedStatus];
}

function isExpectedStatus(response, expectedStatus) {
  const expected = expectedStatuses(expectedStatus);
  if (!expected) {
    return response.ok;
  }

  return expected.includes(response.status);
}

function toastRegion() {
  return document.getElementById("toast-region");
}

function httpErrorMessage(response, statusMessages) {
  const reason =
    statusMessages?.[response.status] ??
    DEFAULT_STATUS_MESSAGES[response.status] ??
    response.statusText ??
    DEFAULT_ERROR_MESSAGE;

  return `HTTP ${response.status}: ${reason}`;
}

async function serverMessage(response) {
  try {
    const { message } = await response.json();
    return message ? `${message[0].toUpperCase()}${message.slice(1)}.` : null;
  } catch (err) {
    return null;
  }
}

export function clearInlineError(inlineError) {
  if (!inlineError) {
    return;
  }

  inlineError.textContent = "";
  inlineError.hidden = true;
}

const TOAST_ICONS = { success: "check", info: "activity", error: "alert", conflict: "alert" };

function toastIcon(name) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", "icon");
  svg.setAttribute("aria-hidden", "true");
  const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
  use.setAttribute("href", `#i-${name}`);
  svg.append(use);
  return svg;
}

export function showToast(
  message,
  { tone = "info", icon = TOAST_ICONS[tone], duration = TOAST_TIMEOUT_MS, key = message, action, onClose } = {},
) {
  const region = toastRegion();
  [...region.children].find((el) => el.dataset.key === key)?.remove();

  const toast = document.createElement("div");
  toast.className = "toast";
  toast.dataset.tone = tone;
  toast.dataset.key = key;
  toast.setAttribute("role", tone === "error" ? "alert" : "status");

  const text = document.createElement("p");
  text.textContent = message;
  toast.append(toastIcon(icon), text);

  let timer = 0;
  const close = () => {
    window.clearTimeout(timer);
    toast.remove();
    onClose?.();
  };
  const start = () => {
    window.clearTimeout(timer);
    timer = window.setTimeout(() => toast.isConnected && close(), duration);
  };

  if (action) {
    const link = document.createElement("a");
    link.className = "btn btn-ghost";
    link.href = action.href;
    link.textContent = action.label;
    link.addEventListener("click", close);
    toast.append(link);
  }
  const dismiss = document.createElement("button");
  dismiss.className = "icon-btn";
  dismiss.type = "button";
  dismiss.setAttribute("aria-label", "Dismiss");
  dismiss.append(toastIcon("x"));
  dismiss.addEventListener("click", close);
  toast.append(dismiss);

  toast.addEventListener("pointerenter", () => window.clearTimeout(timer));
  toast.addEventListener("pointerleave", start);
  toast.addEventListener("focusin", () => window.clearTimeout(timer));
  toast.addEventListener("focusout", start);

  region.append(toast);
  if (region.children.length > MAX_TOASTS) region.firstElementChild.remove();
  start();
}

function showInlineError(message, inlineError) {
  if (inlineError) {
    inlineError.textContent = message;
    inlineError.hidden = false;
  }
}

export function showApiError(message, inlineError) {
  if (inlineError) {
    showInlineError(message, inlineError);
  } else {
    showToast(message, { tone: "error" });
  }
}

export async function requestApi(
  url,
  options = {},
  { expectedStatus = null, inlineError = null, statusMessages = {}, explained = [] } = {},
) {
  clearInlineError(inlineError);

  let response;
  try {
    response = await fetch(url, options);
  } catch (err) {
    console.error("API request failed:", err);
    showApiError(NETWORK_ERROR_MESSAGE, inlineError);
    return {
      ok: false,
      response: null,
      status: null,
      message: NETWORK_ERROR_MESSAGE,
      networkError: true,
    };
  }

  if (!isExpectedStatus(response, expectedStatus)) {
    const signInNeeded = response.status === 401 && !statusMessages?.[401];
    const message = signInNeeded
      ? DEFAULT_STATUS_MESSAGES[401]
      : ((explained.includes(response.status) && (await serverMessage(response))) ||
        httpErrorMessage(response, statusMessages));
    if (signInNeeded) {
      showInlineError(message, inlineError);
      document.dispatchEvent(new Event(SIGN_IN_NEEDED));
    } else {
      showApiError(message, inlineError);
    }
    return {
      ok: false,
      response,
      status: response.status,
      message,
      networkError: false,
    };
  }

  return {
    ok: true,
    response,
    status: response.status,
    message: null,
    networkError: false,
  };
}
