/* Zero-CDN Knowledge (Memory & Skills) UI module for AAF Cockpit & Health.
 * SECURITY INVARIANT: Strict DOM construction only (`createElement` + `textContent`).
 * Never use unsafe HTML injection APIs anywhere in this file.
 */
(() => {
  "use strict";

  function el(tag, props, children) {
    const node = document.createElement(tag);
    if (props) {
      for (const [k, v] of Object.entries(props)) {
        if (v === undefined || v === null) continue;
        if (k === "className") node.className = String(v);
        else if (k === "text") node.textContent = String(v);
        else if (k === "style" && typeof v === "object") {
          for (const [sk, sv] of Object.entries(v)) node.style[sk] = sv;
        } else if (k.startsWith("on") && typeof v === "function") {
          node.addEventListener(k.slice(2).toLowerCase(), v);
        } else if (k === "disabled" || k === "checked" || k === "selected") {
          node[k] = Boolean(v);
        } else if (k === "value") {
          node.value = String(v);
        } else {
          node.setAttribute(k, String(v));
        }
      }
    }
    if (Array.isArray(children)) {
      for (const c of children) {
        if (c === null || c === undefined || c === false) continue;
        node.appendChild(typeof c === "string" ? document.createTextNode(c) : c);
      }
    }
    return node;
  }

  function clearNode(node) {
    while (node && node.firstChild) node.removeChild(node.firstChild);
  }

  function tr(key, fallback, vars) {
    if (window.AafI18n && typeof window.AafI18n.t === "function") {
      const val = window.AafI18n.t(key, vars);
      if (val && val !== key) return val;
    }
    let out = fallback || key;
    if (vars && typeof vars === "object") {
      for (const [k, v] of Object.entries(vars)) {
        out = out.replaceAll("{" + k + "}", String(v));
      }
    }
    return out;
  }

  function fmtDate(ts) {
    if (!ts || ts <= 0) return "—";
    try {
      return new Date(ts * 1000).toLocaleString();
    } catch (_) {
      return String(ts);
    }
  }

  function repoBaseName(root) {
    if (!root) return "";
    const parts = String(root).replace(/\/+$/, "").split("/");
    return parts[parts.length - 1] || root;
  }

  async function withButtonLock(btn, loadingText, fn, onError) {
    if (!btn || btn.disabled) return;
    const prev = btn.textContent;
    btn.disabled = true;
    if (loadingText) btn.textContent = loadingText;
    try {
      await fn();
    } catch (err) {
      if (typeof onError === "function") onError(err);
    } finally {
      btn.disabled = false;
      btn.textContent = prev;
    }
  }

  function buildTelemetryStrip(summary, compact) {
    const wrap = el("div", { className: "card", style: { marginBottom: "12px" } });
    const head = el("div", {
      style: {
        display: "flex",
        justifyContent: "space-between",
        alignItems: "center",
        gap: "8px",
        flexWrap: "wrap",
        marginBottom: "8px",
      },
    });
    head.appendChild(
      el("div", {
        className: "kv-title",
        style: { marginBottom: "0" },
        text: tr("know.telemetryTitle", "Memory & Skills Telemetry (Observational)"),
      })
    );
    if (compact) {
      head.appendChild(
        el("a", {
          href: "/?view=knowledge",
          className: "btn-sm",
          style: { textDecoration: "none" },
          text: tr("know.openTab", "Open Knowledge Tab →"),
        })
      );
    }
    wrap.appendChild(head);

    if (!summary) {
      wrap.appendChild(
        el("div", {
          className: "muted",
          text: tr("know.selectRepoHint", "Select a repository to view memory telemetry."),
        })
      );
      return wrap;
    }
    if (summary.available === false) {
      wrap.appendChild(
        el("div", {
          className: "pill pill-warn",
          text: tr(
            "know.schemaUnavailable",
            "Memory store unavailable on schema v{v} (read-only mode does not migrate).",
            { v: summary.schema_version ?? "?" }
          ),
        })
      );
      return wrap;
    }

    const row = el("div", {
      style: { display: "flex", gap: "8px", flexWrap: "wrap", marginBottom: "10px" },
    });
    const statPill = (label, value, cls) =>
      el("span", { className: "pill " + (cls || "pill-slate") }, [
        el("span", { text: label + ": " }),
        el("strong", { text: String(value) }),
      ]);
    row.appendChild(statPill(tr("know.stored", "Stored"), summary.stored_count ?? 0, "pill-slate"));
    row.appendChild(statPill(tr("know.effective", "Effective"), summary.effective_count ?? 0, "pill-ok"));
    row.appendChild(
      statPill(tr("know.expired", "Decayed/Expired"), summary.expired_or_decayed_count ?? 0, "pill-warn")
    );
    row.appendChild(statPill(tr("know.distilled", "Distilled"), summary.distilled_events ?? 0, "pill-info"));
    row.appendChild(
      statPill(tr("know.reinforced", "Reinforced"), summary.reinforcements_count ?? 0, "pill-ok")
    );
    row.appendChild(
      statPill(
        tr("know.injections", "Injections (≥)"),
        summary.injections_lower_bound ?? 0,
        "pill-slate"
      )
    );
    // Guardrail counter shown strictly separately from memory cohort denominator.
    row.appendChild(
      statPill(
        tr("know.guardBlocked", "Guardrail Blocked"),
        summary.run_guard_blocked_count ?? 0,
        (summary.run_guard_blocked_count || 0) > 0 ? "pill-warn" : "pill-slate"
      )
    );
    wrap.appendChild(row);

    const cohort = summary.cohort || {};
    const withArm = cohort.with_memory || { tasks: 0, first_pass_clear: 0, rate_pct: null };
    const withoutArm = cohort.without_memory || { tasks: 0, first_pass_clear: 0, rate_pct: null };
    const cohortBox = el("div", {
      style: {
        fontSize: "12.5px",
        padding: "8px 10px",
        borderRadius: "8px",
        border: "1px solid var(--border)",
        background: "var(--surface2, var(--bg))",
      },
    });
    const armLine = (label, arm) => {
      const rate = arm.rate_pct !== null && arm.rate_pct !== undefined ? arm.rate_pct + "%" : "—";
      return label + ": " + arm.first_pass_clear + "/" + arm.tasks + " (" + rate + ")";
    };
    cohortBox.appendChild(
      el("div", {
        style: { fontWeight: "600", marginBottom: "4px" },
        text: tr(
          "know.cohortHead",
          "First-Pass Gate Cohort (observational, single-repo since first injection)"
        ),
      })
    );
    cohortBox.appendChild(
      el("div", {
        className: "mono",
        style: { fontSize: "12px" },
        text:
          armLine(tr("know.withMemory", "With memory"), withArm) +
          "   |   " +
          armLine(tr("know.withoutMemory", "Without memory"), withoutArm),
      })
    );
    if (!cohort.sufficient_data) {
      cohortBox.appendChild(
        el("div", {
          className: "muted",
          style: { fontSize: "11.5px", marginTop: "4px" },
          text: tr(
            "know.insufficient",
            "Rates hidden until both arms reach ≥ {min} post-epoch tasks (pre-epoch excluded: {pre}).",
            { min: cohort.min_arm_size || 10, pre: cohort.pre_epoch_excluded || 0 }
          ),
        })
      );
    }
    wrap.appendChild(cohortBox);
    return wrap;
  }

  function createController(ctx) {
    const state = {
      repo: "",
      repos: [],
      category: "",
      status: "all",
      available: true,
      schemaVersion: 8,
      memories: [],
      skillsData: null,
      summary: null,
      matchResult: null,
      prunePreview: null,
      loading: false,
      error: "",
      editing: null,
      showAddForm: false,
      loadSeq: 0,
    };

    const getReadOnly = () => Boolean(ctx.isReadOnly && ctx.isReadOnly());
    const reportErr = (err) => {
      state.error = (err && err.message) || String(err);
      render();
    };

    function normalizeRepoItem(item) {
      if (typeof item === "string") return item.trim();
      if (item && typeof item === "object") {
        const raw = item.repo_root || item.path || "";
        return typeof raw === "string" ? raw.trim() : "";
      }
      return "";
    }

    function syncReposFromPayload(payload) {
      const list = Array.isArray(payload && payload.repos) ? payload.repos : [];
      const fromMeta = typeof ctx.getRepos === "function" ? ctx.getRepos() || [] : [];
      const merged = [
        ...new Set([...list, ...fromMeta].map(normalizeRepoItem).filter(Boolean)),
      ].sort();
      state.repos = merged;
      if (payload && payload.repo_root && merged.includes(payload.repo_root)) {
        state.repo = payload.repo_root;
      } else if ((!state.repo || !merged.includes(state.repo)) && merged.length > 0) {
        state.repo = merged[0];
      }
    }

    async function loadAll() {
      const mount = ctx.mountEl();
      if (!mount) return;
      const seq = ++state.loadSeq;
      state.loading = true;
      state.error = "";
      render();
      try {
        const qRepo = state.repo ? "repo=" + encodeURIComponent(state.repo) : "";
        const memParams = [];
        if (state.repo) memParams.push("repo=" + encodeURIComponent(state.repo));
        if (state.category) memParams.push("category=" + encodeURIComponent(state.category));
        if (state.status && state.status !== "all") {
          memParams.push("status=" + encodeURIComponent(state.status));
        }
        const memUrl = "/api/memories" + (memParams.length ? "?" + memParams.join("&") : "");
        const memRes = await ctx.api(memUrl);
        if (seq !== state.loadSeq) return;
        syncReposFromPayload(memRes);
        state.available = memRes.available !== false;
        state.schemaVersion = memRes.schema_version ?? memRes.schema ?? 8;
        state.memories = Array.isArray(memRes.memories) ? memRes.memories : [];

        const effectiveRepo = state.repo ? "?repo=" + encodeURIComponent(state.repo) : qRepo ? "?" + qRepo : "";
        const [skRes, sumRes] = await Promise.allSettled([
          ctx.api("/api/skills" + effectiveRepo),
          ctx.api("/api/knowledge/summary" + effectiveRepo),
        ]);
        if (seq !== state.loadSeq) return;
        state.skillsData = skRes.status === "fulfilled" ? skRes.value : null;
        state.summary = sumRes.status === "fulfilled" ? sumRes.value : null;
        if (ctx.updateBadge) ctx.updateBadge(state.memories.length);
      } catch (e) {
        if (seq !== state.loadSeq) return;
        state.error = (e && e.message) || String(e);
      } finally {
        if (seq === state.loadSeq) {
          state.loading = false;
          render();
        }
      }
    }

    function renderToolbar() {
      const bar = el("div", {
        className: "card",
        style: {
          display: "flex",
          gap: "8px",
          flexWrap: "wrap",
          alignItems: "center",
          marginBottom: "12px",
        },
      });
      const repoSel = el("select", {
        "aria-label": tr("know.repoSelect", "Repository"),
        style: { padding: "6px 8px", borderRadius: "8px", border: "1px solid var(--border)", background: "var(--surface)", color: "var(--ink)" },
        onchange: (ev) => {
          state.repo = ev.target.value;
          state.prunePreview = null;
          state.matchResult = null;
          loadAll();
        },
      });
      if (state.repos.length === 0) {
        repoSel.appendChild(el("option", { value: "", text: tr("know.noRepos", "No repositories") }));
      } else {
        for (const r of state.repos) {
          repoSel.appendChild(
            el("option", {
              value: r,
              text: repoBaseName(r),
              selected: r === state.repo,
            })
          );
        }
      }
      bar.appendChild(repoSel);

      const catSel = el("select", {
        "aria-label": tr("know.category", "Category"),
        style: { padding: "6px 8px", borderRadius: "8px", border: "1px solid var(--border)", background: "var(--surface)", color: "var(--ink)" },
        onchange: (ev) => {
          state.category = ev.target.value;
          loadAll();
        },
      });
      for (const [val, lbl] of [
        ["", tr("know.catAll", "All categories")],
        ["convention", "convention"],
        ["pitfall", "pitfall"],
        ["path", "path"],
        ["test", "test"],
      ]) {
        catSel.appendChild(el("option", { value: val, text: lbl, selected: val === state.category }));
      }
      bar.appendChild(catSel);

      const stSel = el("select", {
        "aria-label": tr("know.status", "Status"),
        style: { padding: "6px 8px", borderRadius: "8px", border: "1px solid var(--border)", background: "var(--surface)", color: "var(--ink)" },
        onchange: (ev) => {
          state.status = ev.target.value;
          loadAll();
        },
      });
      for (const [val, lbl] of [
        ["all", tr("know.statusAll", "All statuses")],
        ["active", tr("know.statusActive", "Active")],
        ["expired", tr("know.statusExpired", "Decayed / Expired")],
      ]) {
        stSel.appendChild(el("option", { value: val, text: lbl, selected: val === state.status }));
      }
      bar.appendChild(stSel);

      const refreshBtn = el("button", {
        type: "button",
        className: "btn-sm",
        text: tr("know.refresh", "Refresh"),
        onclick: (ev) => withButtonLock(ev.currentTarget, tr("know.loading", "Loading…"), loadAll),
      });
      bar.appendChild(refreshBtn);

      const previewPruneBtn = el("button", {
        type: "button",
        className: "btn-sm",
        text: tr("know.prunePreview", "Prune Preview"),
        disabled: !state.repo || !state.available,
        onclick: (ev) =>
          withButtonLock(
            ev.currentTarget,
            tr("know.loading", "Loading…"),
            async () => {
              const url = "/api/memories/prune?repo=" + encodeURIComponent(state.repo);
              state.prunePreview = await ctx.api(url);
              render();
            },
            reportErr
          ),
      });
      bar.appendChild(previewPruneBtn);

      if (!getReadOnly() && state.available) {
        const addBtn = el("button", {
          type: "button",
          className: "btn-sm btn-primary",
          text: state.showAddForm
            ? tr("know.closeAdd", "Close Form")
            : tr("know.addMemory", "+ Add Memory"),
          disabled: !state.repo,
          onclick: () => {
            state.showAddForm = !state.showAddForm;
            render();
          },
        });
        bar.appendChild(addBtn);
      }

      return bar;
    }

    function renderAddForm() {
      if (!state.showAddForm || getReadOnly() || !state.available) return null;
      const card = el("div", { className: "card", style: { marginBottom: "12px" } });
      card.appendChild(el("div", { className: "kv-title", text: tr("know.addMemoryTitle", "Add Operator Memory Rule") }));
      const keyIn = el("input", { type: "text", placeholder: "key (e.g. sqlite-wal)", style: { width: "100%", marginBottom: "6px" } });
      const catIn = el("select", { style: { width: "100%", marginBottom: "6px", padding: "6px" } }, [
        el("option", { value: "convention", text: "convention" }),
        el("option", { value: "pitfall", text: "pitfall" }),
        el("option", { value: "path", text: "path" }),
        el("option", { value: "test", text: "test" }),
      ]);
      const scopeIn = el("input", { type: "text", placeholder: "scope_glob (e.g. crates/aaf-engine/** or ** for convention)", value: "**", style: { width: "100%", marginBottom: "6px" } });
      const confIn = el("input", { type: "number", min: "1", max: "100", value: "80", style: { width: "120px", marginBottom: "6px" } });
      const expIn = el("input", { type: "number", min: "1", max: "3650", placeholder: "expires_days (optional)", style: { width: "180px", marginBottom: "6px", marginLeft: "8px" } });
      const contentIn = el("textarea", { rows: "3", placeholder: "Rule content (<= 512 UTF-8 bytes)", style: { width: "100%", marginBottom: "8px" } });
      const msg = el("div", { className: "muted", style: { fontSize: "12px", marginBottom: "6px" } });
      const submitBtn = el("button", {
        type: "button",
        className: "btn-sm btn-primary",
        text: tr("know.save", "Save Memory"),
        onclick: (ev) =>
          withButtonLock(ev.currentTarget, tr("know.saving", "Saving…"), async () => {
            msg.textContent = "";
            try {
              const payload = {
                repo_root: state.repo,
                key: keyIn.value.trim(),
                category: catIn.value,
                scope_glob: scopeIn.value.trim(),
                confidence: Number(confIn.value || 80),
                content: contentIn.value.trim(),
              };
              if (expIn.value.trim()) payload.expires_days = Number(expIn.value.trim());
              const res = await ctx.api("/api/memories", { method: "POST", body: JSON.stringify(payload) });
              state.showAddForm = false;
              const evNote = Array.isArray(res.evicted_ids) && res.evicted_ids.length
                ? " (evicted " + res.evicted_ids.length + " old row(s))"
                : "";
              if (ctx.toast) ctx.toast(tr("know.savedToast", "Memory saved") + evNote);
              await loadAll();
            } catch (err) {
              msg.textContent = (err && err.message) || String(err);
            }
          }),
      });
      card.appendChild(keyIn);
      card.appendChild(catIn);
      card.appendChild(scopeIn);
      card.appendChild(el("div", null, [confIn, expIn]));
      card.appendChild(contentIn);
      card.appendChild(msg);
      card.appendChild(submitBtn);
      return card;
    }

    function renderPruneBox() {
      if (!state.prunePreview) return null;
      const s = state.prunePreview.summary || {};
      const total = (s.expired || 0) + (s.low_confidence || 0) + (s.over_cap || 0);
      const box = el("div", {
        className: "card",
        style: { marginBottom: "12px", display: "flex", justifyContent: "space-between", alignItems: "center", gap: "8px", flexWrap: "wrap" },
      });
      box.appendChild(
        el("div", {
          text: tr(
            "know.pruneSummary",
            "Prune dry-run: {total} row(s) eligible (expired={exp}, low_conf={low}, over_cap={cap}).",
            { total, exp: s.expired || 0, low: s.low_confidence || 0, cap: s.over_cap || 0 }
          ),
        })
      );
      if (!getReadOnly() && total > 0 && state.available) {
        box.appendChild(
          el("button", {
            type: "button",
            className: "btn-sm btn-err",
            text: tr("know.pruneApply", "Apply Prune"),
            onclick: (ev) => {
              if (!window.confirm(tr("know.confirmPrune", "Prune stale memories for this repository?"))) return;
              withButtonLock(
                ev.currentTarget,
                tr("know.pruning", "Pruning…"),
                async () => {
                  await ctx.api("/api/memories/prune", {
                    method: "POST",
                    body: JSON.stringify({ repo_root: state.repo }),
                  });
                  state.prunePreview = null;
                  if (ctx.toast) ctx.toast(tr("know.prunedToast", "Stale memories pruned"));
                  await loadAll();
                },
                reportErr
              );
            },
          })
        );
      }
      return box;
    }

    function renderMemoriesPanel() {
      const card = el("div", { className: "card", style: { marginBottom: "14px" } });
      card.appendChild(
        el("div", {
          className: "kv-title",
          text: tr("know.memoriesTitle", "Structured Repo Memories") + " (" + state.memories.length + ")",
        })
      );
      if (!state.available) {
        card.appendChild(
          el("div", {
            className: "muted",
            text: tr("know.schemaUnavailable", "Memory store unavailable on schema v{v}.", { v: state.schemaVersion }),
          })
        );
        return card;
      }
      if (state.memories.length === 0) {
        card.appendChild(el("div", { className: "muted", text: tr("know.noMemories", "No memories stored for this repository yet.") }));
        return card;
      }

      const tableWrap = el("div", { className: "table-wrap" });
      const table = el("table");
      const thead = el("thead", null, [
        el("tr", null, [
          el("th", { text: "ID" }),
          el("th", { text: tr("know.colKey", "Category / Key / Scope") }),
          el("th", { text: tr("know.colContent", "Content") }),
          el("th", { text: tr("know.colConf", "Conf (Eff/Stored)") }),
          el("th", { text: tr("know.colProv", "Provenance / Hits") }),
          el("th", { text: tr("know.colActions", "Actions") }),
        ]),
      ]);
      table.appendChild(thead);
      const tbody = el("tbody");
      for (const m of state.memories) {
        const isEdit = state.editing && state.editing.id === m.id;
        const trRow = el("tr");
        trRow.appendChild(el("td", { className: "mono", text: "#" + m.id }));
        trRow.appendChild(
          el("td", null, [
            el("span", { className: "pill pill-slate", text: m.category }),
            el("div", { className: "mono", style: { fontWeight: "600", marginTop: "3px" }, text: m.key }),
            el("div", { className: "muted mono", style: { fontSize: "11px" }, text: m.scope_glob }),
          ])
        );

        if (isEdit) {
          const editContent = el("textarea", { rows: "2", style: { width: "100%" }, value: state.editing.content });
          editContent.oninput = (ev) => { state.editing.content = ev.target.value; };
          const editConf = el("input", { type: "number", min: "1", max: "100", style: { width: "70px" }, value: state.editing.confidence });
          editConf.oninput = (ev) => { state.editing.confidence = Number(ev.target.value || 1); };
          trRow.appendChild(el("td", null, [editContent]));
          trRow.appendChild(el("td", null, [editConf]));
        } else {
          trRow.appendChild(el("td", { style: { maxWidth: "360px", overflowWrap: "anywhere" }, text: m.content }));
          trRow.appendChild(
            el("td", {
              className: "mono",
              text: (m.effective_confidence ?? m.confidence) + " / " + m.confidence,
            })
          );
        }

        const provCell = el("td", { style: { fontSize: "11.5px" } }, [
          el("div", { text: m.source_kind + (m.source_task_id ? " (" + m.source_task_id + ")" : "") }),
          el("div", { className: "muted", text: "hits=" + (m.hits || 0) + " · used=" + fmtDate(m.last_used_at) }),
        ]);
        trRow.appendChild(provCell);

        const actCell = el("td", { style: { whiteSpace: "nowrap" } });
        if (!getReadOnly()) {
          if (isEdit) {
            actCell.appendChild(
              el("button", {
                type: "button",
                className: "btn-sm btn-primary",
                text: tr("know.save", "Save"),
                onclick: (ev) =>
                  withButtonLock(
                    ev.currentTarget,
                    tr("know.saving", "Saving…"),
                    async () => {
                      await ctx.api("/api/memories/" + m.id, {
                        method: "POST",
                        body: JSON.stringify({
                          repo_root: state.repo,
                          content: state.editing.content,
                          confidence: state.editing.confidence,
                        }),
                      });
                      state.editing = null;
                      if (ctx.toast) ctx.toast(tr("know.updatedToast", "Memory updated"));
                      await loadAll();
                    },
                    reportErr
                  ),
              })
            );
            actCell.appendChild(
              el("button", {
                type: "button",
                className: "btn-sm",
                style: { marginLeft: "4px" },
                text: tr("know.cancel", "Cancel"),
                onclick: () => {
                  state.editing = null;
                  render();
                },
              })
            );
          } else {
            actCell.appendChild(
              el("button", {
                type: "button",
                className: "btn-sm",
                text: tr("know.edit", "Edit"),
                onclick: () => {
                  state.editing = { id: m.id, content: m.content, confidence: m.confidence };
                  render();
                },
              })
            );
            actCell.appendChild(
              el("button", {
                type: "button",
                className: "btn-sm btn-err",
                style: { marginLeft: "4px" },
                text: tr("know.delete", "Delete"),
                onclick: (ev) => {
                  if (!window.confirm(tr("know.confirmDelete", "Delete memory #" + m.id + "?"))) return;
                  withButtonLock(
                    ev.currentTarget,
                    tr("know.deleting", "Deleting…"),
                    async () => {
                      await ctx.api(
                        "/api/memories/" + m.id + "?repo=" + encodeURIComponent(state.repo),
                        { method: "DELETE" }
                      );
                      if (ctx.toast) ctx.toast(tr("know.deletedToast", "Memory deleted"));
                      await loadAll();
                    },
                    reportErr
                  );
                },
              })
            );
          }
        } else {
          actCell.appendChild(el("span", { className: "muted", text: tr("know.readOnly", "read-only") }));
        }
        trRow.appendChild(actCell);
        tbody.appendChild(trRow);
      }
      table.appendChild(tbody);
      tableWrap.appendChild(table);
      card.appendChild(tableWrap);
      return card;
    }

    function renderSkillsPanel() {
      const card = el("div", { className: "card" });
      const sk = state.skillsData || {};
      const skills = Array.isArray(sk.skills) ? sk.skills : [];
      card.appendChild(
        el("div", {
          className: "kv-title",
          text:
            tr("know.skillsTitle", "Discovered Repo Skills") +
            " (" +
            skills.length +
            ") · skipped_symlinks=" +
            (sk.skipped_symlinks || 0) +
            " · skipped_oversized=" +
            (sk.skipped_oversized || 0),
        })
      );

      if (skills.length === 0) {
        card.appendChild(el("div", { className: "muted", style: { marginBottom: "10px" }, text: tr("know.noSkills", "No repo skills discovered under .autofactory/.claude/.agents/.agent/skills.") }));
      } else {
        const list = el("div", { style: { display: "grid", gap: "6px", marginBottom: "12px" } });
        for (const s of skills) {
          list.appendChild(
            el("div", { style: { padding: "6px 8px", border: "1px solid var(--border)", borderRadius: "8px" } }, [
              el("div", { style: { display: "flex", gap: "6px", alignItems: "center", flexWrap: "wrap" } }, [
                el("strong", { className: "mono", text: s.name }),
                el("span", { className: "pill pill-slate", text: s.source_dir }),
                el("span", {
                  className: "pill " + (s.valid_frontmatter ? "pill-ok" : "pill-warn"),
                  text: s.valid_frontmatter ? "frontmatter ok" : "catalog-only",
                }),
              ]),
              el("div", { className: "muted", style: { fontSize: "12px", marginTop: "3px" }, text: s.description || "" }),
            ])
          );
        }
        card.appendChild(list);
      }

      // Interactive Test Skill Match form (works in --read-only too!).
      card.appendChild(el("div", { className: "kv-title", text: tr("know.matchTitle", "Test Progressive Skill Match") }));
      const titleIn = el("input", {
        type: "text",
        placeholder: tr("know.matchTitlePh", "Task title (or leave empty and pass task ID)"),
        style: { width: "100%", marginBottom: "6px" },
      });
      const taskIdIn = el("input", {
        type: "text",
        placeholder: tr("know.matchTaskIdPh", "Optional task ID (e.g. t-12345678)"),
        style: { width: "100%", marginBottom: "6px" },
      });
      const scopeIn = el("input", {
        type: "text",
        placeholder: tr("know.matchScopePh", "Optional comma-separated scope paths (e.g. crates/aaf-engine/src/db/schema.rs)"),
        style: { width: "100%", marginBottom: "6px" },
      });
      const matchErr = el("div", { className: "muted", style: { fontSize: "12px", marginBottom: "6px" } });
      const matchBtn = el("button", {
        type: "button",
        className: "btn-sm btn-primary",
        text: tr("know.runMatch", "Run Skill Match"),
        disabled: !state.repo,
        onclick: (ev) =>
          withButtonLock(ev.currentTarget, tr("know.matching", "Matching…"), async () => {
            matchErr.textContent = "";
            try {
              const body = { repo_root: state.repo };
              if (taskIdIn.value.trim()) {
                body.task_id = taskIdIn.value.trim();
              } else {
                body.title = titleIn.value.trim();
                body.scope = scopeIn.value
                  .split(",")
                  .map((s) => s.trim())
                  .filter(Boolean);
              }
              state.matchResult = await ctx.api("/api/skills/match", {
                method: "POST",
                body: JSON.stringify(body),
              });
              render();
            } catch (err) {
              matchErr.textContent = (err && err.message) || String(err);
            }
          }),
      });
      card.appendChild(titleIn);
      card.appendChild(taskIdIn);
      card.appendChild(scopeIn);
      card.appendChild(matchErr);
      card.appendChild(matchBtn);

      if (state.matchResult) {
        const mr = state.matchResult;
        const resBox = el("div", { style: { marginTop: "10px" } });
        resBox.appendChild(
          el("div", {
            className: "muted mono",
            style: { fontSize: "12px", marginBottom: "6px" },
            text:
              "profile=" +
              (mr.profile || "?") +
              " · catalog=" +
              (mr.catalog ? mr.catalog.length : 0) +
              " · inlined=" +
              (mr.inlined ? mr.inlined.length : 0) +
              " · skipped_symlinks=" +
              (mr.skipped_symlinks || 0),
          })
        );
        const inlinedNames = new Set((mr.inlined || []).map((i) => i.name));
        for (const item of mr.catalog || []) {
          const isIn = inlinedNames.has(item.name);
          resBox.appendChild(
            el("div", { style: { padding: "5px 8px", borderBottom: "1px solid var(--border)", fontSize: "12.5px" } }, [
              el("span", {
                className: "pill " + (isIn ? "pill-ok" : "pill-slate"),
                text: isIn ? "INLINE" : "CATALOG",
              }),
              el("strong", { className: "mono", style: { marginLeft: "6px" }, text: item.name }),
              el("span", {
                className: "muted mono",
                style: { marginLeft: "8px", fontSize: "11.5px" },
                text: "score=" + item.score + " path=" + item.path_hit + " trig=" + item.trigger_hits,
              }),
            ])
          );
        }
        for (const ex of mr.inlined || []) {
          if (ex.excerpt) {
            resBox.appendChild(
              el("pre", {
                className: "mono",
                style: {
                  whiteSpace: "pre-wrap",
                  fontSize: "11.5px",
                  padding: "8px",
                  borderRadius: "8px",
                  border: "1px solid var(--border)",
                  marginTop: "6px",
                  maxHeight: "220px",
                  overflow: "auto",
                },
                text: "[" + ex.name + "]\n" + ex.excerpt,
              })
            );
          }
        }
        card.appendChild(resBox);
      }

      return card;
    }

    function render() {
      const mount = ctx.mountEl();
      if (!mount) return;
      clearNode(mount);
      if (state.error) {
        mount.appendChild(
          el("div", {
            className: "card",
            style: { borderColor: "var(--err)", color: "var(--err)", marginBottom: "10px" },
            text: state.error,
          })
        );
      }
      mount.appendChild(renderToolbar());
      mount.appendChild(buildTelemetryStrip(state.summary, false));
      const addNode = renderAddForm();
      if (addNode) mount.appendChild(addNode);
      const pruneNode = renderPruneBox();
      if (pruneNode) mount.appendChild(pruneNode);
      mount.appendChild(renderMemoriesPanel());
      mount.appendChild(renderSkillsPanel());
    }

    return { load: loadAll, render };
  }

  async function renderStudioCard(container, opts) {
    if (!container) return;
    clearNode(container);
    try {
      const params = [];
      if (opts && opts.repo) params.push("repo=" + encodeURIComponent(opts.repo));
      if (opts && opts.sinceHours) params.push("since_hours=" + encodeURIComponent(opts.sinceHours));
      const url = "/api/knowledge/summary" + (params.length ? "?" + params.join("&") : "");
      const summary = await opts.api(url, opts.signal ? { signal: opts.signal } : undefined);
      container.appendChild(buildTelemetryStrip(summary, true));
    } catch (e) {
      if (e && e.name === "AbortError") return;
      container.appendChild(
        el("div", {
          className: "card muted",
          text: tr("know.summaryUnavailable", "Knowledge summary unavailable for this scope."),
        })
      );
    }
  }

  window.AafKnowledge = {
    createController,
    renderStudioCard,
  };
})();
