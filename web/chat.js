// =============================================================================
// TEXT CHAT MODULE — Simple room chat with localStorage persistence
// =============================================================================
(() => {
    const MAX_MESSAGES = 200;
    const RETENTION_MS = 24 * 60 * 60 * 1000; // 24 hours
    const STORAGE_PREFIX = 'excalibur_chat_';

    // --- DOM ---
    const chatMessages = document.getElementById('chatMessages');
    const chatInput = document.getElementById('chatInput');
    const chatSendBtn = document.getElementById('chatSendBtn');
    const chatUnreadBadge = document.getElementById('chatUnreadBadge');
    const chatTabBtn = document.querySelector('[data-tab="chatPanel"]');
    const chatPanel = document.getElementById('chatPanel');
    const chatCollapseBtn = document.getElementById('chatCollapseBtn');
    const chatReopenBtn = document.getElementById('chatReopenBtn');

    let messages = []; // Current room's messages in memory

    // --- Helpers ---
    function storageKey() {
        return STORAGE_PREFIX + currentRoom;
    }

    function loadMessages() {
        try {
            const raw = localStorage.getItem(storageKey());
            messages = raw ? JSON.parse(raw) : [];
            // Prune messages older than 24 hours
            const cutoff = Date.now() - RETENTION_MS;
            const before = messages.length;
            messages = messages.filter(m => m.timestamp && m.timestamp > cutoff);
            if (messages.length !== before) saveMessages(); // persist pruned list
        } catch {
            messages = [];
        }
    }

    function saveMessages() {
        // Cap at MAX_MESSAGES
        if (messages.length > MAX_MESSAGES) {
            messages = messages.slice(-MAX_MESSAGES);
        }
        try {
            localStorage.setItem(storageKey(), JSON.stringify(messages));
        } catch { /* quota exceeded — silently ignore */ }
    }

    function formatTime(ts) {
        const now = Date.now();
        const diffMs = now - ts;
        const diffMin = Math.floor(diffMs / 60000);

        if (diffMin < 1) return 'just now';
        if (diffMin < 60) return `${diffMin}m ago`;

        const diffHr = Math.floor(diffMin / 60);
        if (diffHr < 24) return `${diffHr}h ago`;

        // Fallback (shouldn't reach here due to 24hr retention)
        const d = new Date(ts);
        return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
    }

    function escapeHtml(str) {
        const div = document.createElement('div');
        div.textContent = str;
        return div.innerHTML;
    }

    function isChatTabActive() {
        return chatPanel && !chatPanel.classList.contains('hidden');
    }

    // --- Rendering ---
    function renderMessages() {
        if (messages.length === 0) {
            chatMessages.innerHTML = '<div class="chat-empty">No messages yet. Say hello! 👋</div>';
            return;
        }

        chatMessages.innerHTML = messages.map(msg => {
            const isSelf = msg.sid === socket.id;
            return `
                <div class="chat-msg ${isSelf ? 'self' : ''}">
                    <div class="chat-msg-header">
                        <span class="chat-msg-name">${escapeHtml(msg.name)}${isSelf ? ' (You)' : ''}</span>
                        <span class="chat-msg-time">${formatTime(msg.timestamp)}</span>
                    </div>
                    <div class="chat-msg-text">${escapeHtml(msg.text)}</div>
                </div>
            `;
        }).join('');

        // Auto-scroll to bottom
        chatMessages.scrollTop = chatMessages.scrollHeight;
    }

    function showUnread() {
        if (!isChatTabActive()) {
            chatUnreadBadge.classList.remove('hidden');
        }
    }

    // --- Send ---
    function sendMessage() {
        const text = chatInput.value.trim();
        if (!text || !currentRoom || !socket.isOpen()) return;

        const msg = {
            sid: socket.id,
            name: currentName,
            text: text,
            timestamp: Date.now()
        };

        // Add locally
        messages.push(msg);
        saveMessages();
        renderMessages();

        // Send to server
        socket.emit('chat_message', { text: text, timestamp: msg.timestamp });

        chatInput.value = '';
        chatInput.focus();
    }

    // Offline: say so instead of showing messages nobody will get.
    function setChatOnline(online) {
        chatInput.disabled = !online;
        chatSendBtn.disabled = !online;
        chatInput.placeholder = online ? 'Say something…' : 'Chat is paused until you reconnect';
    }
    socket.on('close', () => setChatOnline(false));
    socket.on('joined', () => setChatOnline(true));

    // --- Event Listeners ---
    chatSendBtn.addEventListener('click', sendMessage);
    chatInput.addEventListener('keydown', (e) => {
        if (e.key === 'Enter' && !e.shiftKey) {
            e.preventDefault();
            sendMessage();
        }
    });
    if (chatCollapseBtn && chatReopenBtn && chatPanel) {
        chatCollapseBtn.addEventListener('click', () => {
            chatPanel.classList.add('hidden');
            chatReopenBtn.classList.remove('hidden');
        });
        chatReopenBtn.addEventListener('click', () => {
            chatPanel.classList.remove('hidden');
            chatReopenBtn.classList.add('hidden');
            chatUnreadBadge.classList.add('hidden');
        });
    }

    // --- Notification tone (Web Audio API; debounced to 1/sec) ---
    let toneCtx = null;
    let lastToneTime = 0;
    function playMessageTone() {
        const now = Date.now();
        if (now - lastToneTime < 1000) return;
        lastToneTime = now;
        try {
            if (!toneCtx) toneCtx = new (window.AudioContext || window.webkitAudioContext)();
            if (toneCtx.state === 'suspended') toneCtx.resume();

            const t = toneCtx.currentTime;
            const osc = toneCtx.createOscillator();
            const gain = toneCtx.createGain();
            osc.type = 'sine';
            osc.frequency.setValueAtTime(880, t);
            osc.frequency.setValueAtTime(1100, t + 0.07);
            gain.gain.setValueAtTime(0, t);
            gain.gain.linearRampToValueAtTime(0.12, t + 0.02);
            gain.gain.linearRampToValueAtTime(0, t + 0.18);
            osc.connect(gain).connect(toneCtx.destination);
            osc.start(t);
            osc.stop(t + 0.2);
        } catch { /* ignore */ }
    }

    // Receive message from others
    socket.on('chat_message', (data) => {
        const msg = {
            sid: data.sid,
            name: data.name,
            text: data.text,
            timestamp: data.timestamp || Date.now()
        };

        messages.push(msg);
        saveMessages();
        renderMessages();
        showUnread();

        // Don't tone for our own echoed messages (server doesn't echo to sender,
        // but guard anyway for safety).
        if (msg.sid !== socket.id) playMessageTone();
    });

    // Clear unread when switching to chat tab
    if (chatTabBtn) {
        chatTabBtn.addEventListener('click', () => {
            chatUnreadBadge.classList.add('hidden');
        });
    }

    // --- Room lifecycle hooks ---
    // Load chat when entering a room — uses MutationObserver on appLayout
    const appLayoutEl = document.getElementById('appLayout');
    let lastRoom = '';

    const observer = new MutationObserver(() => {
        if (!appLayoutEl.classList.contains('hidden') && currentRoom && currentRoom !== lastRoom) {
            lastRoom = currentRoom;
            loadMessages();
            renderMessages();
        } else if (appLayoutEl.classList.contains('hidden') && lastRoom) {
            lastRoom = '';
            messages = [];
            chatMessages.innerHTML = '<div class="chat-empty">No messages yet. Say hello! 👋</div>';
            chatUnreadBadge.classList.add('hidden');
        }
    });
    observer.observe(appLayoutEl, { attributes: true, attributeFilter: ['class'] });
})();
