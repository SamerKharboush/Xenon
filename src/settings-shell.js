/* Xenon Settings shell: grouped glass sidebar with inline-SVG icons,
   client-side search filter, scroll-spy title, save-state.
   Pure client-side enhancement; the page's existing inline script keeps all
   element ids, invoke() calls and listeners working unchanged. */
(function () {
    'use strict';

    // Monochrome SF-like glyphs (24x24 viewBox), drawn with currentColor.
    const ICONS = {
        identity: '<path d="M12 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8Zm0 2c-4 0-7 2-7 5v1h14v-1c0-3-3-5-7-5Z"/>',
        provider: '<path d="M4 5h16v11H4zM4 9h16M8 20h8M12 16v4"/>',
        roles: '<path d="M12 3 3 8l9 5 9-5-9-5ZM3 12l9 5 9-5M3 16l9 5 9-5"/>',
        pack: '<path d="M4 8h16v12H4zM4 8l2-4h12l2 4M12 8v12M8 12h2M14 12h2"/>',
        reflex: '<path d="M13 2 4 14h6l-1 8 9-12h-6l1-8Z"/>',
        agent: '<path d="M12 3v4M6 7h12v10H6zM9 11h.01M15 11h.01M9 20v-3M15 20v-3"/>',
        personality: '<path d="M12 21s-7-4.5-9-9a5 5 0 0 1 9-3 5 5 0 0 1 9 3c-2 4.5-9 9-9 9Z"/>',
        voice: '<path d="M4 9h4l5-4v14l-5-4H4zM16 9a3 3 0 0 1 0 6M18.5 6.5a6.5 6.5 0 0 1 0 11"/>',
        wake: '<path d="M12 4a8 8 0 0 0 0 16 8 8 0 0 0 0-16Zm0 0v16M4 12h16"/>',
        tools: '<path d="M14 4a5 5 0 0 0-6 6L3 15v6h6l5-5a5 5 0 0 0 6-6l-3 3-2-2 3-3a5 5 0 0 0-4-4Z"/>',
        plugins: '<path d="M9 3v4M15 3v4M7 7h10v4a5 5 0 0 1-10 0V7ZM12 16v5"/>',
        performance: '<path d="M12 20a8 8 0 1 1 8-8M12 12l5-3"/>',
        permissions: '<path d="M12 3 5 6v5c0 4 3 7 7 9 4-2 7-5 7-9V6l-7-3Zm-2 9 1.5 1.5L15 9"/>',
        updates: '<path d="M12 4v10M8 10l4 4 4-4M5 20h14"/>',
        support: '<path d="M12 20s-6-4-8-8a4 4 0 0 1 8-2 4 4 0 0 1 8 2c-2 4-8 8-8 8Z"/>',
    };

    // Grouped sidebar order (System Settings style). Titles match data-title.
    const GROUPS = [
        { title: 'General', items: ['Identity', 'Personality'] },
        { title: 'Intelligence', items: ['AI Provider Hub', 'Agent Models & Permissions', 'Agent', 'Reflex'] },
        { title: 'Local', items: ['Local pack', 'Performance'] },
        { title: 'Voice', items: ['Voice & Audio', 'Voice & Wake word'] },
        { title: 'Extensions', items: ['Tools & MCP', 'Plugins'] },
        { title: 'System', items: ['Permissions', 'Updates', 'Support Xenon ♥'] },
    ];
    const ICON_FOR = {
        'Identity': 'identity', 'Personality': 'personality',
        'AI Provider Hub': 'provider', 'Agent Models & Permissions': 'roles',
        'Agent': 'agent', 'Reflex': 'reflex',
        'Local pack': 'pack', 'Performance': 'performance',
        'Voice & Audio': 'voice', 'Voice & Wake word': 'wake',
        'Tools & MCP': 'tools', 'Plugins': 'plugins',
        'Permissions': 'permissions', 'Updates': 'updates',
        'Support Xenon ♥': 'support',
    };

    function svgIcon(name) {
        const p = ICONS[name] || ICONS.identity;
        return '<svg viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' + p + '</svg>';
    }

    function boot() {
        const content = document.getElementById('settings-content');
        const nav = document.getElementById('settings-nav');
        const compact = document.getElementById('settings-nav-compact');
        const search = document.getElementById('settings-search');
        const titleEl = document.getElementById('settings-title');
        if (!content || !nav) return;

        const sections = Array.from(content.querySelectorAll('.section[data-section]'));
        const byTitle = {};
        sections.forEach(function (section, i) {
            const title = section.dataset.title || (section.querySelector('h2') ? section.querySelector('h2').textContent : 'Section ' + (i + 1));
            if (!section.id) section.id = 'section-' + (i + 1);
            byTitle[title] = section;
        });

        const items = [];
        const compactButtons = [];

        function makeNavButton(section, title) {
            const btn = document.createElement('button');
            btn.type = 'button';
            btn.className = 'nav-item';
            btn.dataset.target = section.id;
            btn.dataset.title = title;
            const icon = document.createElement('span');
            icon.className = 'nav-icon';
            icon.innerHTML = svgIcon(ICON_FOR[title]);
            const label = document.createElement('span');
            label.className = 'nav-label';
            label.textContent = title;
            btn.appendChild(icon);
            btn.appendChild(label);
            btn.addEventListener('click', function () {
                section.scrollIntoView({ behavior: 'smooth', block: 'start' });
                setActive(section.id);
            });
            return btn;
        }

        GROUPS.forEach(function (group) {
            const groupEl = document.createElement('div');
            groupEl.className = 'nav-group';
            const head = document.createElement('div');
            head.className = 'nav-group-title';
            head.textContent = group.title;
            groupEl.appendChild(head);
            group.items.forEach(function (title) {
                const section = byTitle[title];
                if (!section) return;
                const btn = makeNavButton(section, title);
                groupEl.appendChild(btn);
                items.push({ section: section, btn: btn, title: title });
            });
            nav.appendChild(groupEl);
        });

        const empty = document.createElement('div');
        empty.className = 'nav-empty';
        empty.textContent = 'No sections match.';
        empty.hidden = true;
        nav.appendChild(empty);

        // compact segmented bar (narrow layout)
        if (compact) {
            sections.forEach(function (section) {
                const title = section.dataset.title || '';
                const seg = document.createElement('button');
                seg.type = 'button';
                seg.dataset.target = section.id;
                seg.dataset.title = title;
                seg.textContent = title;
                seg.setAttribute('role', 'tab');
                seg.addEventListener('click', function () {
                    section.scrollIntoView({ behavior: 'smooth', block: 'start' });
                    setActive(section.id);
                });
                compact.appendChild(seg);
                compactButtons.push(seg);
            });
        }

        function setActive(id) {
            items.forEach(function (it) {
                const on = it.section.id === id;
                it.btn.classList.toggle('active', on);
                it.btn.setAttribute('aria-current', on ? 'page' : 'false');
            });
            compactButtons.forEach(function (b) {
                const on = b.dataset.target === id;
                b.classList.toggle('active', on);
                b.setAttribute('aria-selected', on ? 'true' : 'false');
            });
            if (titleEl) {
                const it = items.find(function (x) { return x.section.id === id; });
                if (it) titleEl.textContent = it.title;
            }
        }

        // scroll spy: active nav + toolbar title follow the visible section
        let ticking = false;
        content.addEventListener('scroll', function () {
            if (ticking) return;
            ticking = true;
            requestAnimationFrame(function () {
                ticking = false;
                const top = content.scrollTop + 80;
                let current = items[0] && items[0].section;
                items.forEach(function (it) {
                    if (it.section.offsetTop <= top) current = it.section;
                });
                if (current) setActive(current.id);
            });
        }, { passive: true });
        if (items[0]) setActive(items[0].section.id);

        // search filter: client-side, by section text
        function applyFilter(q) {
            q = q.trim().toLowerCase();
            let shown = 0;
            items.forEach(function (it) {
                const hay = (it.title + ' ' + it.section.textContent).toLowerCase();
                const match = !q || hay.indexOf(q) !== -1;
                it.section.classList.toggle('is-filtered-out', !match);
                it.btn.hidden = !match;
                if (match) shown++;
            });
            // hide empty group headers
            Array.from(nav.querySelectorAll('.nav-group')).forEach(function (g) {
                const any = Array.from(g.querySelectorAll('.nav-item')).some(function (b) { return !b.hidden; });
                g.hidden = !any;
            });
            empty.hidden = shown !== 0;
        }
        if (search) {
            search.addEventListener('input', function () { applyFilter(search.value); });
            search.addEventListener('search', function () { applyFilter(search.value); });
        }

        // save-state
        const saveBtn = document.getElementById('save');
        const stateEl = document.getElementById('save-state');
        const statusEl = document.getElementById('settings-status');
        if (stateEl) {
            const setState = function (text, cls) {
                stateEl.textContent = text;
                stateEl.className = 'save-state hint' + (cls ? ' ' + cls : '');
            };
            content.addEventListener('input', function () { setState('Unsaved changes', 'is-dirty'); });
            content.addEventListener('change', function () { setState('Unsaved changes', 'is-dirty'); });
            if (saveBtn) {
                const watch = new MutationObserver(function () {
                    const t = (saveBtn.textContent || '').trim();
                    if (t.indexOf('Saving') === 0) setState('Saving…', 'is-saving');
                    else if (t.indexOf('Saved') === 0) setState('Saved', 'is-saved');
                    else setState('Unsaved changes', 'is-dirty');
                });
                watch.observe(saveBtn, { childList: true, subtree: true, characterData: true });
            }
            if (statusEl) {
                new MutationObserver(function () {
                    const t = (statusEl.textContent || '').trim();
                    if (t) setState(t, '');
                }).observe(statusEl, { childList: true, subtree: true, characterData: true });
            }
        }

        // Local pack: device line as chip row
        const deviceEl = document.getElementById('pack-device');
        if (deviceEl) {
            const chips = document.createElement('span');
            chips.className = 'device-chips';
            const initialText = deviceEl.textContent;
            deviceEl.textContent = '';
            deviceEl.appendChild(chips);
            const renderChips = function (text) {
                const raw = (text || '').trim();
                if (!raw) { chips.textContent = 'Checking this Mac…'; return; }
                chips.innerHTML = '';
                raw.split('·').forEach(function (part) {
                    const p = part.trim();
                    if (!p) return;
                    const c = document.createElement('span');
                    c.className = 'chip';
                    c.textContent = p;
                    chips.appendChild(c);
                });
            };
            renderChips(initialText);
            new MutationObserver(function () {
                if (deviceEl.firstChild !== chips) {
                    const raw = deviceEl.textContent;
                    deviceEl.textContent = '';
                    deviceEl.appendChild(chips);
                    renderChips(raw);
                }
            }).observe(deviceEl, { childList: true, characterData: true, subtree: true });
        }

        // Local pack: per-component progress bars
        const tbody = document.getElementById('pack-tbody');
        if (tbody) {
            const addBars = function () {
                Array.from(tbody.querySelectorAll('tr')).forEach(function (tr) {
                    const last = tr.lastElementChild;
                    if (!last) return;
                    if (!last.querySelector('.progress')) {
                        const p = document.createElement('progress');
                        p.className = 'progress comp-progress';
                        p.value = 0; p.max = 100;
                        p.style.display = 'none';
                        last.insertBefore(p, last.firstChild);
                    }
                    const running = last.textContent.indexOf('…') !== -1;
                    const bar = last.querySelector('.progress');
                    if (bar) {
                        bar.style.display = running ? '' : 'none';
                        if (running) bar.removeAttribute('value'); else bar.value = 0;
                    }
                });
            };
            new MutationObserver(addBars).observe(tbody, { childList: true, subtree: true });
            addBars();
        }

        // overall progress mirror
        ['pack-progress', 'reflex-progress'].forEach(function (id) {
            const el = document.getElementById(id);
            if (!el) return;
            const bar = document.createElement('progress');
            bar.className = 'progress';
            bar.value = 0; bar.max = 100;
            bar.hidden = true;
            el.style.display = 'none';
            if (el.parentNode) el.parentNode.insertBefore(bar, el.nextSibling);
            const sync = function () {
                const t = (el.textContent || '');
                const m = t.match(/(\d+)\s*%/);
                const hidden = el.hidden || !t.trim();
                bar.hidden = hidden;
                if (!hidden && m) bar.value = parseInt(m[1], 10);
                else if (!hidden) bar.removeAttribute('value');
            };
            new MutationObserver(sync).observe(el, { childList: true, characterData: true, subtree: true, attributes: true, attributeFilter: ['hidden'] });
            sync();
        });
    }

    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', boot);
    } else {
        boot();
    }
})();