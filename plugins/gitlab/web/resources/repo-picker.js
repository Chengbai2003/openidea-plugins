/* Searchable workspace repository picker for the GitLab packaged hub view. */
(() => {
  "use strict";

  const FRAME_RE = /^[0-9a-f]{32}$/;
  const OVERFLOW_KEYS = new Set(["more-actions", "preferences", "settings"]);
  const OVERFLOW_ICONS = new Set(["more", "more-horizontal", "more-vertical"]);

  let latestMeta = null;
  let latestRepoButton = null;
  let dialog = null;
  let searchInput = null;
  let clearBtn = null;
  let countNode = null;
  let listNode = null;
  let currentPayload = null;
  let flatOptions = [];
  let activeIndex = -1;
  let shouldRestoreFocus = true;

  function validFrame() {
    const frame = window.uiKitFrameId;
    return typeof frame === "string" && FRAME_RE.test(frame) ? frame : null;
  }

  function el(tag, text, className) {
    const node = document.createElement(tag);
    if (text != null) node.textContent = text;
    if (className) node.className = className;
    return node;
  }

  function fuzzyScore(text, needle) {
    if (!text || !needle) return 0;
    let ti = 0;
    let score = 0;
    let consecutive = 0;
    for (let ni = 0; ni < needle.length; ni++) {
      const ch = needle[ni];
      const found = text.indexOf(ch, ti);
      if (found < 0) return 0;
      const isBoundary = found === 0 || "/_- .".includes(text[found - 1]);
      if (found === ti) {
        consecutive += 1;
        score += 4 + Math.min(consecutive * 2, 12);
      } else {
        consecutive = 0;
        score += isBoundary ? 6 : 1;
      }
      ti = found + 1;
    }
    return score;
  }

  function matchToken(item, token) {
    const name = (item.name || "").toLocaleLowerCase();
    const path = (item.path || "").toLocaleLowerCase();
    const place = (item.place || "").toLocaleLowerCase();
    const branch = (item.branch || "").toLocaleLowerCase();

    if (name === token) return 1000;
    if (name.startsWith(token)) return 400;
    const nameIdx = name.indexOf(token);
    if (nameIdx >= 0) {
      return nameIdx > 0 && "/_-.".includes(name[nameIdx - 1]) ? 300 : 220;
    }
    if (path.includes(token)) return 160;
    if (place.includes(token)) return 120;
    if (branch && branch.includes(token)) return 60;

    const fName = fuzzyScore(name, token);
    if (fName > 0) return 40 + Math.min(fName, 50);
    const fPath = fuzzyScore(path, token);
    if (fPath > 0) return 25 + Math.min(fPath, 35);
    const fPlace = fuzzyScore(place, token);
    if (fPlace > 0) return 15 + Math.min(fPlace, 25);
    return 0;
  }

  function filterRepositories(items, query) {
    const list = Array.isArray(items) ? items : [];
    const tokens = String(query || "").trim().toLocaleLowerCase().split(/\s+/).filter(Boolean);
    if (!tokens.length) return list.slice();

    const scored = [];
    for (let index = 0; index < list.length; index++) {
      const item = list[index];
      let total = 0;
      let matched = true;
      for (const token of tokens) {
        const s = matchToken(item, token);
        if (s <= 0) {
          matched = false;
          break;
        }
        total += s;
      }
      if (matched) scored.push({ item, score: total, index });
    }
    scored.sort((a, b) => b.score - a.score || a.index - b.index);
    return scored.map(entry => entry.item);
  }

  function findRepoToolbarButton() {
    const toolbar = document.getElementById("toolbar");
    if (!toolbar || !latestRepoButton) return null;
    const buttons = [...toolbar.querySelectorAll(":scope > button")];
    const candidate = buttons[latestRepoButton.index];
    if (candidate && candidate.querySelector(".action-label")?.textContent === latestRepoButton.label) {
      return candidate;
    }
    return buttons.find(b => b.querySelector(".action-label")?.textContent === latestRepoButton.label) || null;
  }

  function applyRepoButtonMeta() {
    const button = findRepoToolbarButton();
    if (!button) return;
    button.dataset.gitlabRepoButton = "true";
    button.setAttribute("aria-haspopup", "dialog");
    const tooltip = latestMeta && latestMeta.label === latestRepoButton?.label && typeof latestMeta.tooltip === "string"
      ? latestMeta.tooltip
      : latestRepoButton?.label || "Repository";
    if (tooltip) button.title = tooltip;
  }

  function trackToolbarModel(model) {
    if (!Array.isArray(model?.toolbar)) {
      latestRepoButton = null;
      return;
    }
    const inlineButtons = new Set(
      model.body?.kind === "form" && Array.isArray(model.body.fields)
        ? model.body.fields.flatMap(field => model.fieldActions?.[field.key]?.button || [])
        : []
    );
    const visible = model.toolbar.filter(b => b.enabled && !b.key.startsWith("section:") && !inlineButtons.has(b.key));
    const order = b => {
      const overflow = b.key === "more-actions" || OVERFLOW_ICONS.has(b.icon);
      if (overflow) return 2;
      return OVERFLOW_KEYS.has(b.key) ? 1 : 0;
    };
    const ordered = visible.slice().sort((a, b) => order(a) - order(b));
    const idx = ordered.findIndex(b => b.key === "repo");
    latestRepoButton = idx >= 0 ? { index: idx, label: ordered[idx].label } : null;
  }

  function ensureDialog() {
    if (dialog) return dialog;
    dialog = el("dialog", null, "ui-dialog gitlab-repo-picker");
    dialog.id = "gitlab-repo-picker";
    dialog.setAttribute("aria-labelledby", "gitlab-repo-picker-title");

    const header = el("div", null, "gitlab-repo-header");
    const title = el("h2", "Switch Repository");
    title.id = "gitlab-repo-picker-title";
    countNode = el("span", "", "gitlab-repo-count");
    const closeBtn = el("button", null, "ui-button ui-icon-button");
    closeBtn.type = "button";
    closeBtn.title = "Close";
    closeBtn.setAttribute("aria-label", "Close");
    const closeIcon = el("span");
    closeIcon.dataset.uiIcon = "close";
    closeBtn.append(closeIcon);
    closeBtn.addEventListener("click", () => closeDialog(true));
    header.append(title, countNode, closeBtn);

    const searchBar = el("div", null, "gitlab-repo-search-bar");
    const searchWrap = el("label", null, "gitlab-repo-search-wrap");
    const hiddenLabel = el("span", "Filter repositories", "ui-visually-hidden");
    const searchIcon = el("span", null, "search-icon");
    searchIcon.dataset.uiIcon = "search";
    searchIcon.setAttribute("aria-hidden", "true");
    searchInput = el("input", null, "ui-input");
    searchInput.id = "gitlab-repo-picker-search";
    searchInput.type = "search";
    searchInput.placeholder = "Filter by name, group/repo, path, or branch…";
    searchInput.autocomplete = "off";
    searchInput.spellcheck = false;
    searchInput.setAttribute("role", "combobox");
    searchInput.setAttribute("aria-autocomplete", "list");
    searchInput.setAttribute("aria-expanded", "true");
    searchInput.setAttribute("aria-controls", "gitlab-repo-picker-list");
    searchWrap.append(hiddenLabel, searchIcon, searchInput);

    clearBtn = el("button", null, "ui-button ui-icon-button");
    clearBtn.type = "button";
    clearBtn.hidden = true;
    clearBtn.title = "Clear search";
    clearBtn.setAttribute("aria-label", "Clear search");
    const clearIcon = el("span");
    clearIcon.dataset.uiIcon = "close";
    clearBtn.append(clearIcon);
    clearBtn.addEventListener("click", () => {
      searchInput.value = "";
      renderList();
      searchInput.focus({ preventScroll: true });
    });
    searchBar.append(searchWrap, clearBtn);

    listNode = el("div", null, "gitlab-repo-list ui-scroll-area");
    listNode.id = "gitlab-repo-picker-list";
    listNode.setAttribute("role", "listbox");
    listNode.setAttribute("aria-label", "GitLab repositories");

    const footer = el("div", null, "gitlab-repo-footer");
    const hint = el("span", "↑↓ Navigate · Enter Switch · Esc Close", "gitlab-repo-hint");
    const cancelBtn = el("button", "Cancel", "ui-button");
    cancelBtn.type = "button";
    cancelBtn.addEventListener("click", () => closeDialog(true));
    footer.append(hint, cancelBtn);

    dialog.append(header, searchBar, listNode, footer);

    searchInput.addEventListener("input", () => renderList());
    dialog.addEventListener("keydown", e => {
      if (e.key === "Escape") {
        e.preventDefault();
        closeDialog(true);
        return;
      }
      if (e.key === "ArrowDown") {
        e.preventDefault();
        moveActive(1);
        return;
      }
      if (e.key === "ArrowUp") {
        e.preventDefault();
        moveActive(-1);
        return;
      }
      if (e.key === "PageDown") {
        e.preventDefault();
        moveActive(6);
        return;
      }
      if (e.key === "PageUp") {
        e.preventDefault();
        moveActive(-6);
        return;
      }
      if (e.key === "Enter" && (e.target === searchInput || e.target?.closest?.(".gitlab-repo-item"))) {
        e.preventDefault();
        confirmActive();
      }
    });
    dialog.addEventListener("click", e => {
      if (e.target === dialog) closeDialog(true);
    });
    dialog.addEventListener("close", () => {
      if (shouldRestoreFocus) {
        findRepoToolbarButton()?.focus({ preventScroll: true });
      }
      shouldRestoreFocus = true;
    });

    document.body.append(dialog);
    window.uiKitControls?.enhance(dialog);
    return dialog;
  }

  function buildOptionNode(entry, index) {
    const btn = el("button", null, "gitlab-repo-item");
    btn.type = "button";
    btn.id = `gitlab-repo-option-${index}`;
    btn.setAttribute("role", "option");
    btn.setAttribute("aria-selected", String(index === activeIndex));
    btn.dataset.repoRoot = entry.root;
    btn.title = `${entry.path} (${entry.place})`;
    if (entry.selected) btn.classList.add("gitlab-repo-item--current");
    if (entry._quickActive) btn.classList.add("gitlab-repo-item--active-file");
    if (index === activeIndex) btn.classList.add("gitlab-repo-item--active");

    const primary = el("div", null, "gitlab-repo-primary");
    const title = el("span", null, "gitlab-repo-title");
    const path = String(entry.path || entry.name || "");
    const slash = path.lastIndexOf("/");
    if (slash > 0 && slash < path.length - 1) {
      title.append(
        el("span", path.slice(0, slash + 1), "gitlab-repo-group"),
        el("strong", path.slice(slash + 1), "gitlab-repo-name")
      );
    } else {
      title.append(el("strong", path, "gitlab-repo-name"));
    }
    primary.append(title);

    const badges = el("span", null, "gitlab-repo-badges");
    if (entry._quickActive || entry._matchesActiveFile) {
      badges.append(el("span", "Active file", "gitlab-repo-badge gitlab-repo-badge--active-file"));
    }
    if (entry.selected) {
      badges.append(el("span", "Current", "gitlab-repo-badge gitlab-repo-badge--current"));
    }
    if (badges.childElementCount > 0) primary.append(badges);

    const secondary = el("div", null, "gitlab-repo-secondary");
    secondary.append(el("span", entry.place || "", "gitlab-repo-place"));
    if (entry.branch) {
      secondary.append(el("span", entry.branch, "gitlab-repo-branch"));
    }

    btn.append(primary, secondary);
    btn.addEventListener("pointerenter", () => {
      if (activeIndex !== index) setActiveIndex(index, false);
    });
    btn.addEventListener("click", () => selectRepository(entry.root));
    return btn;
  }

  function setActiveIndex(nextIndex, scroll = true) {
    if (!flatOptions.length) {
      activeIndex = -1;
      searchInput?.removeAttribute("aria-activedescendant");
      return;
    }
    activeIndex = ((nextIndex % flatOptions.length) + flatOptions.length) % flatOptions.length;
    const nodes = listNode.querySelectorAll(".gitlab-repo-item");
    nodes.forEach((node, idx) => {
      const active = idx === activeIndex;
      node.classList.toggle("gitlab-repo-item--active", active);
      node.setAttribute("aria-selected", String(active));
      if (active) {
        searchInput?.setAttribute("aria-activedescendant", node.id);
        if (scroll) node.scrollIntoView({ block: "nearest" });
      }
    });
  }

  function moveActive(delta) {
    if (!flatOptions.length) return;
    if (activeIndex < 0) setActiveIndex(delta >= 0 ? 0 : flatOptions.length - 1, true);
    else setActiveIndex(activeIndex + delta, true);
  }

  function selectRepository(root) {
    const frame = validFrame();
    if (!frame || typeof root !== "string" || !root) return;
    closeDialog(false);
    window.openidea?.postMessage(JSON.stringify({
      channel: "gitlab-repo-select",
      frameId: frame,
      root
    }));
  }

  function confirmActive() {
    const entry = flatOptions[activeIndex];
    if (entry) selectRepository(entry.root);
  }

  function closeDialog(restoreFocus) {
    shouldRestoreFocus = restoreFocus !== false;
    if (dialog?.open) dialog.close();
  }

  function renderList() {
    if (!currentPayload || !listNode) return;
    const query = searchInput.value || "";
    const trimmed = query.trim();
    clearBtn.hidden = !trimmed;

    const allItems = Array.isArray(currentPayload.items) ? currentPayload.items : [];
    const activeFile = currentPayload.activeFileRepo || null;
    const filtered = filterRepositories(allItems, query);

    const total = allItems.length;
    countNode.textContent = trimmed
      ? `${filtered.length} of ${total}`
      : `${total} ${total === 1 ? "repository" : "repositories"}`;

    listNode.replaceChildren();
    flatOptions = [];

    if (!trimmed && activeFile) {
      const quickEntry = { ...activeFile, _quickActive: true };
      flatOptions.push(quickEntry);
      listNode.append(el("div", "Active file", "gitlab-repo-section"));
      listNode.append(buildOptionNode(quickEntry, 0));
      if (allItems.length > 0) {
        listNode.append(el("div", "All repositories", "gitlab-repo-section"));
      }
    }

    if (!filtered.length) {
      activeIndex = -1;
      searchInput.removeAttribute("aria-activedescendant");
      const empty = el("div", null, "gitlab-repo-empty");
      empty.append(el("p", `No repositories match "${trimmed}".`));
      const reset = el("button", "Clear search", "ui-button");
      reset.type = "button";
      reset.addEventListener("click", () => {
        searchInput.value = "";
        renderList();
        searchInput.focus({ preventScroll: true });
      });
      empty.append(reset);
      listNode.append(empty);
      return;
    }

    for (const item of filtered) {
      const entry = {
        ...item,
        _matchesActiveFile: Boolean(trimmed && activeFile && item.root === activeFile.root)
      };
      const idx = flatOptions.length;
      flatOptions.push(entry);
      listNode.append(buildOptionNode(entry, idx));
    }

    let initialIndex = 0;
    if (!trimmed && !activeFile) {
      const selectedIdx = flatOptions.findIndex(item => item.selected);
      if (selectedIdx >= 0) initialIndex = selectedIdx;
    }
    setActiveIndex(initialIndex, true);
  }

  function openDialog(payload) {
    if (!payload || !Array.isArray(payload.items)) return;
    ensureDialog();
    currentPayload = payload;
    searchInput.value = "";
    renderList();
    if (!dialog.open) dialog.showModal();
    searchInput.focus({ preventScroll: true });
    requestAnimationFrame(() => {
      if (dialog?.open) searchInput.focus({ preventScroll: true });
    });
  }

  function keepDialogFocus() {
    if (dialog?.open && !dialog.contains(document.activeElement)) {
      searchInput?.focus({ preventScroll: true });
    }
  }

  window.openidea?.onMessage(text => {
    let message;
    try { message = JSON.parse(text); } catch { return; }
    const frame = validFrame();
    if (!frame || message.frameId !== frame) return;

    if (message.channel === "gitlab-repo-meta" && message.payload && typeof message.payload === "object") {
      latestMeta = message.payload;
      queueMicrotask(applyRepoButtonMeta);
      return;
    }
    if (message.channel === "gitlab-repo-picker" && message.payload && typeof message.payload === "object") {
      openDialog(message.payload);
      return;
    }
    if (message.channel === "ui-kit" && message.model) {
      trackToolbarModel(message.model);
      queueMicrotask(() => {
        applyRepoButtonMeta();
        keepDialogFocus();
      });
    }
  });

  window.gitlabRepoPicker = Object.freeze({
    filterRepositories,
    openDialog,
    closeDialog: () => closeDialog(true)
  });
})();
