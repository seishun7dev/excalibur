/*
 * reactions.js — Floating emoji reactions over the stream.
 *
 * Hooks up the bottom-bar reaction buttons. Each click:
 *   1. spawns a floating emoji over the local video (the CSS animation
 *      handles the visual)
 *   2. broadcasts {type:'reaction', emoji} over the WebSocket so peers
 *      see it too.
 *
 * Receiving: listens on the existing WS for incoming reactions and
 * spawns them locally.
 *
 * Requires:
 *   - #reactionTray (delegated click target)
 *   - #reactionLayer (where floats are appended)
 */
(function () {
  'use strict';

  const TRAY  = document.getElementById('reactionTray');
  const LAYER = document.getElementById('reactionLayer');
  if (!TRAY || !LAYER) return;

  const REACTION_TTL_MS = 2700;       // matches keyframe length
  const MAX_INFLIGHT     = 24;
  const SEND_THROTTLE_MS = 250;       // rate-limit outgoing

  let lastSendAt = 0;

  function spawn(emoji, originXPct) {
    if (LAYER.childElementCount >= MAX_INFLIGHT) return;
    const node = document.createElement('div');
    node.className = 'floating-reaction';
    node.textContent = emoji;
    // randomize horizontal position (or use the supplied one for incoming)
    const xPct = (originXPct == null)
      ? 10 + Math.random() * 80
      : Math.max(2, Math.min(98, originXPct));
    node.style.left = xPct + '%';
    // tiny rotation for personality
    const rot = (Math.random() * 14 - 7).toFixed(1);
    node.style.transform = 'rotate(' + rot + 'deg)';
    LAYER.appendChild(node);
    setTimeout(() => node.remove(), REACTION_TTL_MS);
  }

  function send(emoji) {
    const now = Date.now();
    if (now - lastSendAt < SEND_THROTTLE_MS) return false;
    lastSendAt = now;
    socket.emit('reaction', { emoji, x: 10 + Math.random() * 80 });
    return true;
  }

  // Local clicks
  TRAY.addEventListener('click', (e) => {
    const btn = e.target.closest('.reaction-btn');
    if (!btn) return;
    const emoji = btn.dataset.emoji || btn.textContent.trim();
    if (!emoji) return;
    spawn(emoji);
    send(emoji);
  });

  // Incoming reactions arrive on the shared app socket (survives reconnects).
  socket.on('reaction', (msg) => { if (msg && msg.emoji) spawn(msg.emoji, msg.x); });

  // Public helper for app.js to call directly if it wants:
  window.spawnReaction = spawn;
})();
