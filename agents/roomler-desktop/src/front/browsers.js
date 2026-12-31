// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
/*
 * #2092 (FR-100) — the "Browsers" card of the Settings view: the browsers
 * this device has met, taking one off the list, letting in one it refused, and
 * starting the list over.
 *
 * The device service keeps the list and decides who may read and change it;
 * its answer to a change is the list after it, and that is what is painted.
 * A browser's name is what it says of itself, so every text goes in through
 * textContent. A change takes two clicks on its own button, no dialog.
 */
(function () {
  'use strict';
  const { $, invoke, show, hide, setText } = window.Roomler;

  const ARMED_MS = 4000;
  const RESET = '__reset';

  let list = null; // the last answer
  let armed = null; // the button (its label and key, or RESET) clicked once
  let armedTimer = null;
  let busy = false;

  function say(text, isError) {
    const el = $('br-result');
    el.textContent = text;
    el.className = 'banner ' + (isError ? 'banner-error' : 'banner-ok');
    show(el);
  }

  const day = (t) => (t || '').slice(0, 10);

  /* What the device does with a browser it has not met. */
  function policyText(policy) {
    if (policy === 'audit') {
      return 'Every browser can open a session here. Each new one is noted in this list.';
    }
    if (policy === 'off') return 'This device does not check browsers (peer_auth is off).';
    if (policy === 'enforce') return 'Only the browsers on this list can open a session here.';
    return policy ? 'peer_auth is ' + policy + '.' : '';
  }

  function textEl(tag, className, text) {
    const el = document.createElement(tag);
    el.className = className;
    el.textContent = text;
    return el;
  }

  /* One browser: its name and person, `when`, its fingerprint and one button. */
  function row(b, when, label, act) {
    const row = document.createElement('div');
    row.className = 'cfg-row br-row';
    row.style.margin = '10px 0 0';
    row.dataset.key = b.key;

    const who = (b.person || b.user_id) + (b.org ? ' · ' + b.org : '');
    const head = document.createElement('div');
    head.appendChild(textEl('strong', '', b.browser || 'A browser'));
    head.appendChild(textEl('span', 'muted small', ' ' + who));
    row.appendChild(head);

    row.appendChild(textEl('p', 'muted small', when));
    if (b.fingerprint) row.appendChild(textEl('p', 'mono small', b.fingerprint));

    const actions = document.createElement('div');
    actions.className = 'actions';
    const button = document.createElement('button');
    const what = label + ' ' + b.key;
    button.type = 'button';
    if (label === 'Remove') button.className = 'danger';
    button.textContent = armed === what ? 'Confirm ' + label.toLowerCase() : label;
    button.disabled = busy;
    button.addEventListener('click', () => void twoClicks(what, () => act(b.key)));
    actions.appendChild(button);
    row.appendChild(actions);
    return row;
  }

  function browserRow(b) {
    const used = b.last_used
      ? 'Last used ' + day(b.last_used) + ', first seen ' + day(b.first_seen)
      : 'First seen ' + day(b.first_seen);
    return row(b, used, 'Remove', removeOne);
  }

  function refusedRow(b) {
    const at = new Date(b.at);
    const when = isNaN(at) ? 'Refused' : 'Refused ' + at.toLocaleString();
    return row(b, when, 'Trust', trustOne);
  }

  /* `lines` in the element `id`, or nothing of it. */
  function paintLines(id, lines) {
    const el = $(id);
    el.textContent = (lines || []).join('\n');
    if (el.textContent) show(el);
    else hide(el);
  }

  function paint() {
    const rows = $('br-rows');
    const reset = $('btn-br-reset');
    if (!list) return;
    setText('br-policy', policyText(list.policy));
    rows.replaceChildren(...(list.browsers || []).map(browserRow));
    if (!rows.childElementCount) {
      // A list that was not read is not an empty one.
      const none = (list.problems || []).length ? 'No browser to show.' : 'No browser is on the list.';
      rows.appendChild(textEl('p', 'muted small', none));
    }
    const refused = list.refused || [];
    $('br-refused-rows').replaceChildren(...refused.map(refusedRow));
    if (refused.length) show($('br-refused'));
    else hide($('br-refused'));
    paintLines('br-problems', list.problems);
    paintLines('br-notes', list.notes);
    reset.textContent = armed === RESET ? 'Confirm: empty the list' : 'Reset the list';
    reset.disabled = busy;
    show($('br-actions'));
  }

  function disarm() {
    clearTimeout(armedTimer);
    armed = null;
  }

  /* The first click arms the button for a moment, the second does it. */
  async function twoClicks(what, act) {
    if (busy) return;
    if (armed !== what) {
      disarm();
      armed = what;
      armedTimer = setTimeout(() => { disarm(); paint(); }, ARMED_MS);
      paint();
      return;
    }
    disarm();
    busy = true;
    paint();
    try {
      await act();
    } catch (e) {
      say(String(e), true);
    } finally {
      busy = false;
      paint();
    }
  }

  async function removeOne(key) {
    list = await invoke('cmd_browser_remove', { key });
    if ((list.problems || []).length) say('Not every list was changed. See below.', true);
    else if (!list.removed) say('This browser was not on the list any more.', false);
    else if (list.policy === 'enforce') say('Removed. A session it has open goes on. This device refuses its next one.', false);
    else say('Removed. A session it has open goes on. This device meets that browser anew at its next one.', false);
  }

  async function trustOne(key) {
    list = await invoke('cmd_browser_trust', { key });
    if ((list.problems || []).length) say('Not every list was changed. See below.', true);
    else if (!list.added) say('This browser is not among the refused ones any more.', true);
    else say('Trusted. That browser can open a session here now.', false);
  }

  async function resetAll() {
    list = await invoke('cmd_browsers_reset');
    const whole = !(list.problems || []).length && !(list.browsers || []).length;
    if (whole) say('The list is empty. This device meets every browser anew.', false);
    else say('Not every list was emptied. See below.', true);
  }

  async function load() {
    if (busy) return;
    try {
      const answer = await invoke('cmd_browsers');
      if (busy) return; // a change began meanwhile; its answer is newer
      list = answer;
      paint();
    } catch (e) {
      list = null;
      disarm();
      setText('br-policy', '');
      hide($('br-actions'));
      hide($('br-problems'));
      hide($('br-notes'));
      hide($('br-refused'));
      $('br-rows').replaceChildren(textEl('p', 'muted small', String(e)));
    }
  }

  document.addEventListener('roomler:view', (ev) => {
    if (ev.detail === 'settings') {
      hide($('br-result'));
      void load();
    }
  });

  /* The settings above changed `peer_auth`: what the list means changed too. */
  document.addEventListener('roomler:browsers', () => void load());

  document.addEventListener('DOMContentLoaded', () => {
    $('btn-br-reset').addEventListener('click', () => void twoClicks(RESET, resetAll));
  });
})();
