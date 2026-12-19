// --- PWA Service Worker Registration (no caching — see sw.js) ---
if ('serviceWorker' in navigator) {
    window.addEventListener('load', async () => {
        try { await navigator.serviceWorker.register('/sw.js'); }
        catch (e) { console.warn('SW registration failed:', e); }
    });
}

// --- Client identity: one per tab, kept across refreshes (sessionStorage),
// so two tabs never collide and a refresh rejoins as the same person.
const CLIENT_ID_KEY = 'excalibur_client_id';
function getClientId() {
    let id = sessionStorage.getItem(CLIENT_ID_KEY);
    if (!id) {
        id = (crypto.randomUUID && crypto.randomUUID()) ||
            Array.from(crypto.getRandomValues(new Uint8Array(16)), b => b.toString(16).padStart(2, '0')).join('');
        sessionStorage.setItem(CLIENT_ID_KEY, id);
    }
    return id;
}
const CLIENT_ID = getClientId();

const SESSION_KEY = 'excalibur_session';

// --- Signaling socket ---
// The server is only needed to find each other; video and voice are
// peer-to-peer and keep running while it sleeps (Render free tier) or
// restarts. So there's no background retry loop: if the socket closes we show
// a Reconnect button, which wakes the server, waits for it, then rejoins.
class Socket {
    constructor() {
        this.id = CLIENT_ID;
        this.ws = null;
        this.handlers = {};
        // Signaling traffic while in a room keeps Render from sleeping.
        setInterval(() => this.emit('ka'), 25000);
    }

    connect() {
        if (this.ws && this.ws.readyState <= WebSocket.OPEN) return;
        const ws = this.ws = new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws`);
        ws.onopen = () => this.fire('open');
        ws.onclose = () => { if (this.ws === ws) { this.ws = null; this.fire('close'); } };
        ws.onmessage = (e) => {
            let msg;
            try { msg = JSON.parse(e.data); } catch { return; }
            this.fire(msg.type, msg.payload || {});
        };
    }

    disconnect() {
        const ws = this.ws;
        this.ws = null;
        if (ws) ws.close();
    }

    isOpen() { return !!this.ws && this.ws.readyState === WebSocket.OPEN; }
    emit(type, payload) { if (this.isOpen()) this.ws.send(JSON.stringify({ type, payload })); }
    on(type, fn) { (this.handlers[type] = this.handlers[type] || []).push(fn); }
    fire(type, payload) { (this.handlers[type] || []).forEach(fn => fn(payload)); }
}

const socket = new Socket();

// --- Application state ---
let peerConnections = new Map(); // sid -> RTCPeerConnection (stream)
let localStream = null;
let isHost = false;
let isWatching = false;
let activeStreamer = null;       // {sid, name} of whoever is streaming
let lastUserList = [];           // latest user_list from the server
let isPreviewHidden = false;

let currentRoom = '';
let currentName = '';
let currentPassword = '';
let wantRoom = false;            // user asked to be in currentRoom
let joinedRoom = false;          // server confirmed at least once
let resumingFromRefresh = null;  // stored session being resumed, if any
let waking = false;

// DOM Elements
const byId = (...ids) => ids.map(id => document.getElementById(id)).find(Boolean) || null;
const welcomeScreen = document.getElementById('welcomeScreen');
const appLayout = document.getElementById('appLayout');
const welcomeName = document.getElementById('welcomeName');
const welcomeRoom = document.getElementById('welcomeRoom');
const welcomePassword = document.getElementById('welcomePassword');
const enterBtn = byId('openRoomBtn', 'enterBtn');
const resumePrompt = document.getElementById('resumePrompt');
const resumeDetails = document.getElementById('resumeDetails');
const resumeBtn = document.getElementById('resumeBtn');
const freshStartBtn = document.getElementById('freshStartBtn');

const localVideo = document.getElementById('localVideo');
const remoteVideo = document.getElementById('remoteVideo');
const userListEl = document.getElementById('userList');
const statusText = document.getElementById('statusText');
const statusIndicator = document.getElementById('statusIndicator');

const errorAlert = document.getElementById('errorAlert');
const errorAlertTitle = document.getElementById('errorAlertTitle');
const errorAlertMessage = document.getElementById('errorAlertMessage');
const errorAlertDismiss = document.getElementById('errorAlertDismiss');

const snackbarContainer = document.getElementById('snackbarContainer');

const startHostBtn = document.getElementById('startHostBtn');
const watchBtn = document.getElementById('watchBtn');
const stopStreamBtn = document.getElementById('stopStreamBtn');
const stopWatchBtn = document.getElementById('stopWatchBtn');
const leaveRoomBtn = document.getElementById('leaveRoomBtn');
const resolutionSelect = document.getElementById('resolutionSelect');
const fpsSelect = document.getElementById('fpsSelect');
const modeSelect = document.getElementById('modeSelect');
const hidePreviewBtn = document.getElementById('hidePreviewBtn');
const videoPlaceholder = document.getElementById('videoPlaceholder');
const streamSettingsBtn = document.getElementById('streamSettingsBtn');
const streamSettingsPopover = document.getElementById('streamSettingsPopover');
const currentRoomChip = document.getElementById('currentRoomChip');
const currentRoomName = document.getElementById('currentRoomName');
const currentRoomLock = currentRoomChip ? currentRoomChip.querySelector('.current-room-lock') : null;
const roomUserCount = byId('roomUserCount', 'currentRoomCount');
const roomInvitePanel = byId('roomInvitePanel', 'tellAFriendCard');
const inviteRoomValue = byId('inviteRoomValue', 'tafRoomName');
const invitePasswordValue = byId('invitePasswordValue', 'tafRoomPass');
const copyRoomBtn = byId('copyRoomBtn', 'copyRoomNameBtn');
const copyPasswordBtn = byId('copyPasswordBtn', 'copyRoomPassBtn');
const tafRevealBtn = document.getElementById('tafRevealBtn');
const roomLiveName = document.getElementById('roomLiveName');
const roomLiveCount = document.getElementById('roomLiveCount');
const streamSummary = document.getElementById('streamSummary');
const streamMeta = document.getElementById('streamMeta');
const passwordRevealBtn = byId('passwordRevealBtn', 'welcomePasswordToggle');
const liveBadge = document.getElementById('liveBadge');
const liveDuration = document.getElementById('liveDuration');
const unreachableBanner = document.getElementById('unreachableBanner');
const unreachableRetryBtn = document.getElementById('unreachableRetryBtn');

let liveStartedAt = 0;
let liveTimer = null;

const STUN_ICE_SERVERS = [
    { urls: 'stun:stun.l.google.com:19302' },
    { urls: 'stun:stun.cloudflare.com:3478' },
    { urls: 'stun:stun1.l.google.com:19302' }
];

const ICE_CONFIG = { iceServers: STUN_ICE_SERVERS };
window._buildIceConfig = () => ICE_CONFIG;

// --- Stored session (lets a refresh offer "Rejoin") ---
function loadStoredSession() {
    try {
        const session = JSON.parse(localStorage.getItem(SESSION_KEY) || 'null');
        return session && session.room && session.name ? session : null;
    } catch (e) {
        localStorage.removeItem(SESSION_KEY);
        return null;
    }
}

function saveStoredSession() {
    if (!currentRoom || !currentName) return;
    localStorage.setItem(SESSION_KEY, JSON.stringify({
        room: currentRoom,
        name: currentName,
        password: currentPassword || '',
        is_host: isHost,
        is_watching: isWatching,
    }));
}

function clearStoredSession() {
    localStorage.removeItem(SESSION_KEY);
}

// --- Joining ---
// This browser's own state; sent with every join so a server that just woke
// up rebuilds the room exactly as it was.
function liveState() {
    const voice = typeof window._voiceState === 'function' ? window._voiceState() : {};
    return {
        is_streaming: !!(isHost && localStream),
        is_watching: isWatching,
        in_voice: !!voice.in_voice,
        muted: !!voice.muted,
        deafened: !!voice.deafened,
    };
}

function sendState() {
    socket.emit('state', liveState());
    saveStoredSession();
}

function sendJoin() {
    socket.emit('join', {
        client_id: CLIENT_ID,
        room: currentRoom,
        name: currentName,
        password: currentPassword || '',
        resume: joinedRoom || !!resumingFromRefresh, // quiet: no "joined" toast
        state: liveState(),
    });
}

const sleep = (ms) => new Promise(r => setTimeout(r, ms));

// Wake the server (a plain HTTP request spins Render up), wait until it
// answers, then open the socket. Used for joining and for the Reconnect button.
async function wakeAndConnect() {
    if (waking || socket.isOpen()) return;
    waking = true;
    showOffline('waking');
    let awake = false;
    const giveUpAt = Date.now() + 120000;
    while (wantRoom && Date.now() < giveUpAt) {
        try {
            const res = await fetch('/health', { cache: 'no-store' });
            if (res.ok) { awake = true; break; }
        } catch (e) { /* still asleep */ }
        await sleep(3000);
    }
    waking = false;
    if (!wantRoom) return;
    if (awake) socket.connect();
    else showOffline('failed');
}

function joinRoom() {
    if (!currentRoom || !currentName) return;
    wantRoom = true;
    hideResumePrompt();
    hideError();
    updateStatus('Joining ' + currentRoom + '…', 'reconnecting');
    if (socket.isOpen()) sendJoin();
    else wakeAndConnect();
}

// --- Offline banner (only while in a room) ---
function showOffline(mode) {
    if (!wantRoom) return;
    const text = unreachableBanner.querySelector('span');
    if (mode === 'waking') {
        text.textContent = 'Waking the server…';
        unreachableRetryBtn.disabled = true;
        unreachableRetryBtn.textContent = 'Waiting…';
        updateStatus('Waking server…', 'reconnecting');
    } else {
        text.textContent = mode === 'failed'
            ? 'Server didn\'t wake up yet.'
            : 'Server asleep. The stream is still running.';
        unreachableRetryBtn.disabled = false;
        unreachableRetryBtn.textContent = mode === 'failed' ? 'Try again' : 'Reconnect';
        updateStatus('Offline', 'error');
    }
    // On first join the welcome screen shows the status; the banner is for in-room.
    unreachableBanner.classList.toggle('hidden', !joinedRoom && mode === 'waking');
}

function hideOffline() {
    unreachableBanner.classList.add('hidden');
}

function showResumePrompt(session) {
    resumeDetails.textContent = `${session.name} in ${session.room}`;
    resumePrompt.classList.remove('hidden');
}

function hideResumePrompt() {
    resumePrompt.classList.add('hidden');
}

function enterRoomUi() {
    welcomeScreen.classList.add('hidden');
    appLayout.classList.remove('hidden');
    leaveRoomBtn.classList.remove('hidden');
    showRoomChip();
    updateRoomDetails();
    updateRoomPresence();
    updateButtonStates();
}

function exitToWelcome() {
    wantRoom = false;
    joinedRoom = false;
    resumingFromRefresh = null;
    socket.disconnect();
    hideOffline();
    resetRoomState();
    leaveRoomBtn.classList.add('hidden');
    appLayout.classList.add('hidden');
    welcomeScreen.classList.remove('hidden');
    hideRoomChip();
    updateStatus('Disconnected', 'error');
}

function resetRoomState() {
    currentRoom = '';
    currentPassword = '';
    activeStreamer = null;
    lastUserList = [];
    isHost = false;
    isWatching = false;
    peerConnections.forEach(pc => pc.close());
    peerConnections.clear();
    localVideo.classList.add('hidden');
    localVideo.srcObject = null;
    remoteVideo.classList.add('hidden');
    remoteVideo.srcObject = null;
    videoPlaceholder.classList.add('hidden');
    userListEl.innerHTML = '';
    hideLive();
    updateRoomDetails();
    updateRoomPresence();
    updateStreamSummary();
}

// --- Welcome init ---
if (localStorage.getItem('streamer_username')) welcomeName.value = localStorage.getItem('streamer_username');
const storedSession = loadStoredSession();
if (storedSession) showResumePrompt(storedSession);

// Never a dead button: a missing field gets focus and a red outline instead.
function flagEmpty(input) {
    input.classList.remove('invalid');
    void input.offsetWidth; // restart the shake
    input.classList.add('invalid');
    input.focus();
}
[welcomeName, welcomeRoom].forEach(input =>
    input.addEventListener('input', () => input.classList.remove('invalid')));
[welcomeName, welcomeRoom, welcomePassword].forEach(input =>
    input.addEventListener('keydown', e => { if (e.key === 'Enter') enterBtn.click(); }));

if (passwordRevealBtn) {
    passwordRevealBtn.addEventListener('click', () => {
        const isHidden = welcomePassword.type === 'password';
        welcomePassword.type = isHidden ? 'text' : 'password';
        passwordRevealBtn.title = isHidden ? 'Hide password' : 'Show password';
        passwordRevealBtn.setAttribute('aria-label', passwordRevealBtn.title);
        const icon = passwordRevealBtn.querySelector('.material-symbols-rounded');
        if (icon) icon.textContent = isHidden ? 'visibility_off' : 'visibility';
    });
}

function escapeHtml(s) {
    const d = document.createElement('div');
    d.textContent = s;
    return d.innerHTML;
}

// --- Welcome → app ---
enterBtn.addEventListener('click', () => {
    const name = welcomeName.value.trim();
    const room = welcomeRoom.value.trim();
    if (!name) return flagEmpty(welcomeName);
    if (!room) return flagEmpty(welcomeRoom);
    localStorage.setItem('streamer_username', name);
    currentName = name;
    currentRoom = room;
    currentPassword = welcomePassword.value;
    resumingFromRefresh = null;
    joinRoom();
});

resumeBtn.addEventListener('click', () => {
    // Rejoin exactly what the card shows, even if another tab saved since.
    const session = storedSession;
    if (!session) return hideResumePrompt();
    currentName = session.name;
    currentRoom = session.room;
    currentPassword = session.password || '';
    isWatching = !!session.is_watching;
    welcomeName.value = currentName;
    welcomeRoom.value = currentRoom;
    welcomePassword.value = currentPassword;
    resumingFromRefresh = session;
    joinRoom();
});

freshStartBtn.addEventListener('click', () => {
    clearStoredSession();
    hideResumePrompt();
    (welcomeName.value ? welcomeRoom : welcomeName).focus();
});

function showRoomChip() {
    currentRoomName.textContent = currentRoom;
    currentRoomChip.classList.remove('hidden');
    if (currentRoomLock) currentRoomLock.classList.toggle('hidden', !currentPassword);
    updateRoomDetails();
}

function hideRoomChip() {
    currentRoomChip.classList.add('hidden');
    updateRoomDetails();
}

function updateRoomDetails() {
    const roomLabel = currentRoom || 'Room';
    if (roomLiveName) roomLiveName.textContent = roomLabel;
    if (inviteRoomValue) inviteRoomValue.textContent = currentRoom || '--';
    if (invitePasswordValue) {
        invitePasswordValue.textContent = currentPassword ? '••••••••' : 'Open room';
    }
    if (roomInvitePanel) {
        roomInvitePanel.classList.toggle('hidden', !currentRoom);
    }
    if (copyPasswordBtn) {
        copyPasswordBtn.disabled = !currentPassword;
        copyPasswordBtn.classList.toggle('hidden', !currentPassword && copyPasswordBtn.id === 'copyRoomPassBtn');
    }
    if (tafRevealBtn) tafRevealBtn.textContent = 'visibility';
}

function updateRoomPresence() {
    const count = lastUserList.length;
    const label = `${count} ${count === 1 ? 'here' : 'here'}`;
    if (roomUserCount) roomUserCount.textContent = label;
    if (roomLiveCount) roomLiveCount.textContent = `· ${label}`;
}

function updateStreamSummary() {
    let text = 'Ready';
    if (isHost) {
        text = `${resolutionSelect.value}p · ${fpsSelect.value}fps · sharing screen`;
    } else if (isWatching) {
        text = 'Watching live';
    } else if (activeStreamer) {
        text = `${activeStreamer.name} is live`;
    }
    if (streamSummary) streamSummary.textContent = text;
    if (streamMeta) streamMeta.textContent = isHost
        ? `${resolutionSelect.value}p · ${fpsSelect.value}fps · live`
        : `${resolutionSelect.value}p · ${fpsSelect.value}fps`;
}

function showLive() {
    if (!liveBadge || !liveDuration) return;
    liveStartedAt = Date.now();
    liveDuration.textContent = '00:00';
    liveBadge.classList.remove('hidden');
    if (liveTimer) clearInterval(liveTimer);
    liveTimer = setInterval(() => {
        const seconds = Math.floor((Date.now() - liveStartedAt) / 1000);
        const h = String(Math.floor(seconds / 3600)).padStart(2, '0');
        const m = String(Math.floor((seconds % 3600) / 60)).padStart(2, '0');
        const s = String(seconds % 60).padStart(2, '0');
        liveDuration.textContent = h !== '00' ? `${h}:${m}:${s}` : `${m}:${s}`;
    }, 1000);
}

function hideLive() {
    if (liveTimer) {
        clearInterval(liveTimer);
        liveTimer = null;
    }
    if (liveBadge) liveBadge.classList.add('hidden');
}

async function copyInviteText(text, label) {
    if (!text) return;
    try {
        await navigator.clipboard.writeText(text);
    } catch (e) {
        const textarea = document.createElement('textarea');
        textarea.value = text;
        textarea.setAttribute('readonly', '');
        textarea.style.position = 'fixed';
        textarea.style.opacity = '0';
        document.body.appendChild(textarea);
        textarea.select();
        document.execCommand('copy');
        textarea.remove();
    }
    showSnackbar(`${label} copied`, 'join');
}

if (copyRoomBtn) {
    copyRoomBtn.addEventListener('click', () => copyInviteText(currentRoom, 'Room'));
}
if (copyPasswordBtn) {
    copyPasswordBtn.addEventListener('click', (e) => {
        if (e.target === tafRevealBtn) return;
        copyInviteText(currentPassword, 'Password');
    });
}
if (tafRevealBtn) {
    tafRevealBtn.addEventListener('click', (e) => {
        e.preventDefault();
        e.stopPropagation();
        if (!currentPassword || !invitePasswordValue) return;
        const isMasked = invitePasswordValue.textContent !== currentPassword;
        invitePasswordValue.textContent = isMasked ? currentPassword : '••••••••';
        tafRevealBtn.textContent = isMasked ? 'visibility_off' : 'visibility';
    });
}

// --- App buttons ---
startHostBtn.addEventListener('click', startHost);
stopStreamBtn.addEventListener('click', stopStream);
stopWatchBtn.addEventListener('click', stopWatching);
watchBtn.addEventListener('click', startWatch);
errorAlertDismiss.addEventListener('click', hideError);

[resolutionSelect, fpsSelect, modeSelect].forEach(el => {
    el.addEventListener('change', updateStreamSettings);
});

hidePreviewBtn.addEventListener('click', () => {
    isPreviewHidden = !isPreviewHidden;
    applyPreviewVisibility();
    hidePreviewBtn.querySelector('.material-symbols-rounded').textContent =
        isPreviewHidden ? 'visibility' : 'visibility_off';
    hidePreviewBtn.title = isPreviewHidden ? 'Show preview' : 'Hide preview';
});

leaveRoomBtn.addEventListener('click', leaveRoom);

// Settings popover (gear button)
streamSettingsBtn.addEventListener('click', (e) => {
    e.stopPropagation();
    const isHidden = streamSettingsPopover.classList.toggle('hidden');
    const isOpen = !isHidden;
    streamSettingsBtn.setAttribute('aria-expanded', String(isOpen));
    if (typeof window._setStatsTabActive === 'function') {
        window._setStatsTabActive(isOpen);
    }
});
document.addEventListener('click', (e) => {
    if (streamSettingsPopover.classList.contains('hidden')) return;
    if (!streamSettingsPopover.contains(e.target) && !streamSettingsBtn.contains(e.target)) {
        streamSettingsPopover.classList.add('hidden');
        streamSettingsBtn.setAttribute('aria-expanded', 'false');
        if (typeof window._setStatsTabActive === 'function') {
            window._setStatsTabActive(false);
        }
    }
});

// Tab switching
document.querySelectorAll('.tab-btn').forEach(btn => {
    btn.addEventListener('click', () => {
        document.querySelectorAll('.tab-btn').forEach(b => b.classList.remove('active'));
        document.querySelectorAll('.tab-pane').forEach(p => p.classList.remove('active'));
        btn.classList.add('active');
        const pane = document.getElementById(btn.dataset.tab);
        if (pane) pane.classList.add('active');
        if (typeof window._setStatsTabActive === 'function') {
            window._setStatsTabActive(btn.dataset.tab === 'metricsPanel');
        }
    });
});


// --- Connection lifecycle ---
socket.on('open', () => {
    hideOffline();
    if (wantRoom) sendJoin();
});

socket.on('close', () => {
    if (wantRoom) showOffline('offline');
});

unreachableRetryBtn.addEventListener('click', wakeAndConnect);

socket.on('joined', (payload = {}) => {
    const firstJoin = !joinedRoom;
    joinedRoom = true;
    if (payload.room) currentRoom = payload.room;
    hideOffline();
    enterRoomUi();

    // Screen capture can't survive a page refresh.
    if (firstJoin && resumingFromRefresh && resumingFromRefresh.is_host) {
        showError('Stream Paused', 'Screen sharing stops on page refresh. Start streaming again when you are ready.');
    }
    resumingFromRefresh = null;
    saveStoredSession();
    updateStatus(isHost ? 'Hosting' : isWatching ? 'Watching Stream' : 'Connected to ' + currentRoom,
        isHost || isWatching ? 'streaming' : 'connected');
});

// --- Core actions ---
function leaveRoom() {
    if (typeof window._cleanupVoiceOnLeave === 'function') window._cleanupVoiceOnLeave();
    if (localStream) {
        localStream.getTracks().forEach(t => t.stop());
        localStream = null;
    }
    if (typeof window._stopMetricsCollection === 'function') window._stopMetricsCollection();
    socket.emit('leave');
    clearStoredSession();
    exitToWelcome();
}

async function startHost() {
    // Open the picker first; only announce once we actually have a stream.
    updateStatus('Selecting source…', 'streaming');
    startHostBtn.disabled = true;

    try {
        await acquireLocalStream();
    } catch (err) {
        startHostBtn.disabled = false;
        updateStatus('Connected to ' + currentRoom, 'connected');
        if (err && err.name !== 'NotAllowedError') {
            updateStatus(`Error: ${err.message}`, 'error');
        }
        return;
    }

    if (!localStream) {
        startHostBtn.disabled = false;
        updateStatus('Connected to ' + currentRoom, 'connected');
        return;
    }

    isHost = true;
    sendState();

    if (typeof window._startMetricsCollection === 'function') window._startMetricsCollection();
    showLive();
    updateStatus('Hosting', 'streaming');
    updateButtonStates();
}

async function acquireLocalStream() {
    const height = parseInt(resolutionSelect.value);
    const fps = parseInt(fpsSelect.value);

    localStream = await navigator.mediaDevices.getDisplayMedia({
        video: {
            height: { ideal: height },
            frameRate: { ideal: fps, max: fps }
        },
        audio: {
            echoCancellation: false,
            noiseSuppression: false,
            autoGainControl: false,
            channelCount: 2
        }
    });

    const videoTrack = localStream.getVideoTracks()[0];
    if (videoTrack) {
        videoTrack.contentHint = modeSelect.value;
        videoTrack.onended = () => stopStream();
    }

    localVideo.srcObject = localStream;
    applyPreviewVisibility();
    remoteVideo.classList.add('hidden');
}

function stopStream() {
    if (localStream) {
        localStream.getTracks().forEach(t => t.stop());
        localStream = null;
    }
    peerConnections.forEach(pc => pc.close());
    peerConnections.clear();

    if (typeof window._stopMetricsCollection === 'function') window._stopMetricsCollection();
    hideLive();
    hideError();

    isHost = false;
    sendState();

    localVideo.classList.add('hidden');
    localVideo.srcObject = null;
    videoPlaceholder.classList.add('hidden');
    updateStatus('Connected to ' + currentRoom, 'connected');
    updateButtonStates();
}

function startWatch() {
    if (!activeStreamer) return;
    isWatching = true;
    watchBtn.classList.add('hidden');
    updateStatus('Connecting to stream…', 'streaming');
    sendState();
    requestOffer();
}

function stopWatching() {
    peerConnections.forEach(pc => pc.close());
    peerConnections.clear();

    isWatching = false;
    sendState();
    remoteVideo.classList.add('hidden');
    remoteVideo.srcObject = null;

    if (typeof window._stopMetricsCollection === 'function') window._stopMetricsCollection();
    hideLive();

    updateButtonStates();
    updateStatus('Connected to ' + currentRoom, 'connected');
}

let lastOfferRequest = 0;
function requestOffer() {
    if (!isWatching || !activeStreamer || peerConnections.has(activeStreamer.sid)) return;
    if (Date.now() - lastOfferRequest < 5000) return; // one already on its way
    lastOfferRequest = Date.now();
    socket.emit('signal', { target: activeStreamer.sid, payload: { type: 'request_offer' } });
}

// The viewer's single rule, run whenever something changes. The P2P link is
// what matters: someone missing from the list (e.g. not back yet after the
// server woke up) doesn't end a stream that is still flowing.
function syncWatching() {
    const streamer = lastUserList.find(u => u.is_streaming && u.sid !== socket.id);
    const prev = activeStreamer;
    const prevStillLinked = prev && peerConnections.has(prev.sid) &&
        !lastUserList.some(u => u.sid === prev.sid);
    if (!streamer && prevStillLinked) return;

    activeStreamer = streamer ? { sid: streamer.sid, name: streamer.name } : null;
    if (!isWatching) return;
    if (!activeStreamer || (prev && prev.sid !== activeStreamer.sid)) {
        showError('Stream Ended', `${(prev && prev.name) || 'The streamer'} has stopped streaming.`);
        stopWatching();
    } else {
        requestOffer();
    }
}

// --- Peer connection helpers ---

function createPeerConnection(peerSid) {
    const pc = new RTCPeerConnection(ICE_CONFIG);

    pc.onicecandidate = (event) => {
        if (event.candidate) {
            socket.emit('signal', { target: peerSid, payload: { candidate: event.candidate } });
        }
    };

    pc.ontrack = (event) => {
        remoteVideo.srcObject = event.streams[0];
        remoteVideo.classList.remove('hidden');
        localVideo.classList.add('hidden');
        updateStatus('Watching Stream', 'streaming');
        document.querySelector('.overlay-msg').textContent = '';
        showLive();
        if (typeof window._startMetricsCollection === 'function') window._startMetricsCollection();
        updateButtonStates();
    };

    // A dead link is dropped; the viewer then asks for a fresh offer if the
    // streamer is still live, or shows "Stream Ended" if not.
    pc.onconnectionstatechange = () => {
        if (pc.connectionState !== 'failed' || peerConnections.get(peerSid) !== pc) return;
        pc.close();
        peerConnections.delete(peerSid);
        lastOfferRequest = 0;
        if (!isHost) syncWatching();
    };

    peerConnections.set(peerSid, pc);
    return pc;
}

function createHostPeerConnection(peerSid) {
    const existing = peerConnections.get(peerSid);
    if (existing) {
        existing.close();
        peerConnections.delete(peerSid);
    }
    const pc = createPeerConnection(peerSid);
    if (localStream) {
        localStream.getTracks().forEach(track => pc.addTrack(track, localStream));
        setPreferredCodec(pc);
    }
    return pc;
}

async function createAndSendOfferToPeer(peerSid) {
    if (!isHost || !localStream) return;
    try {
        const pc = createHostPeerConnection(peerSid);
        let offer = await pc.createOffer();
        offer = { type: 'offer', sdp: enhanceSdp(offer.sdp) };
        await pc.setLocalDescription(offer);
        socket.emit('signal', { target: peerSid, payload: offer });
        setTimeout(() => applyEncodingParametersForPeer(pc), 500);
    } catch (e) {
        console.error('Error creating offer for peer', peerSid, e);
    }
}

function renderUserList() {
    userListEl.innerHTML = '';
    const viewerCount = lastUserList.filter(u => u.is_watching).length;
    updateRoomPresence();

    lastUserList.forEach(user => {
        const item = document.createElement('div');
        const stateClasses = [
            'friend-row',
            'user-item',
            user.is_streaming ? 'streaming' : '',
            user.in_voice ? 'in-voice' : '',
            user.muted ? 'muted' : '',
            user.deafened ? 'deafened' : '',
        ].filter(Boolean).join(' ');
        item.className = stateClasses;
        item.dataset.userId = user.sid;
        const initial = (user.name || '?').charAt(0).toUpperCase();
        const viewerBadge = user.is_streaming && viewerCount > 0
            ? `<span class="viewer-badge">${viewerCount} watching</span>` : '';
        const voiceLabel = user.deafened ? 'deafened' : user.muted ? 'mic muted' : user.in_voice ? 'in voice' : '';
        const statusLabel = user.is_streaming ? 'streaming' : user.is_watching ? 'watching' : voiceLabel || 'in room';
        item.innerHTML = `
            <div class="avatar-placeholder">${initial}</div>
            <div class="user-info">
                <div class="user-name">${escapeHtml(user.name || '')} ${user.sid === socket.id ? '<span class="you-label">(you)</span>' : ''} ${viewerBadge}</div>
                <div class="user-status">${statusLabel}</div>
            </div>
            <span class="friend-voice-badge">${voiceLabel}</span>
        `;
        userListEl.appendChild(item);
    });
}


socket.on('user_list', ({ users = [] }) => {
    lastUserList = users;
    syncWatching();
    renderUserList();
    updateButtonStates();
});

socket.on('peer_left', ({ sid, name }) => {
    if (name) showSnackbar(`${name} left the room`, 'leave');
    const pc = peerConnections.get(sid);
    if (pc) { pc.close(); peerConnections.delete(sid); }
});

socket.on('peer_joined', ({ name }) => {
    if (name) showSnackbar(`${name} joined the room`, 'join');
});

socket.on('error', ({ code, message }) => {
    if (code === 'room_full' || code === 'wrong_password' || code === 'bad_join') {
        const title = code === 'room_full' ? 'Room Full' : code === 'wrong_password' ? 'Wrong Password' : 'Cannot Join';
        showError(title, message || 'Could not join the room');
        clearStoredSession();
        exitToWelcome();
    } else {
        showError('Server Error', message || 'An unexpected error occurred');
    }
});

// --- UI state ---
// The empty stage is the biggest target on screen, so it does the obvious thing.
document.querySelector('.overlay-msg').addEventListener('click', () => {
    if (isHost || isWatching) return;
    if (activeStreamer) watchBtn.click();
    else if (!startHostBtn.disabled) startHostBtn.click();
});

function updateButtonStates() {
    const overlayMsg = document.querySelector('.overlay-msg');

    // Stop buttons
    stopStreamBtn.classList.toggle('hidden', !isHost);
    stopWatchBtn.classList.toggle('hidden', !(isWatching && !isHost));

    // Hide-preview overlay only while hosting
    hidePreviewBtn.classList.toggle('hidden', !isHost);

    if (isHost) {
        startHostBtn.classList.remove('hidden');
        startHostBtn.disabled = true;
        startHostBtn.textContent = 'Sharing screen';
        startHostBtn.classList.add('active');
        watchBtn.classList.add('hidden');
        overlayMsg.textContent = '';
    } else if (isWatching) {
        startHostBtn.classList.add('hidden');
        startHostBtn.classList.remove('active');
        watchBtn.classList.add('hidden');
        overlayMsg.textContent = '';
    } else if (activeStreamer) {
        startHostBtn.classList.add('hidden');
        startHostBtn.classList.remove('active');
        watchBtn.classList.remove('hidden');
        overlayMsg.innerHTML = `${escapeHtml(activeStreamer.name)} is streaming<span class="overlay-cta">Click to watch</span>`;
    } else {
        startHostBtn.classList.remove('hidden');
        startHostBtn.disabled = false;
        startHostBtn.textContent = 'Start stream';
        startHostBtn.classList.remove('active');
        watchBtn.classList.add('hidden');
        overlayMsg.innerHTML = 'Nothing is streaming yet<span class="overlay-cta">Click to share your screen</span>';
    }

    updateStreamSummary();
}

// --- Signaling ---
socket.on('signal', async ({ sender, payload }) => {
    if (isHost) {
        if (payload.type === 'request_offer') {
            await createAndSendOfferToPeer(sender);
        } else if (payload.type === 'answer') {
            const pc = peerConnections.get(sender);
            if (pc) await pc.setRemoteDescription(new RTCSessionDescription(payload));
        } else if (payload.candidate) {
            const pc = peerConnections.get(sender);
            if (pc) {
                try { await pc.addIceCandidate(new RTCIceCandidate(payload.candidate)); }
                catch (e) { /* ignore */ }
            }
        }
    } else {
        if (payload.type === 'offer' && isWatching) {
            const existing = peerConnections.get(sender);
            if (existing) { existing.close(); peerConnections.delete(sender); }
            const pc = createPeerConnection(sender);

            await pc.setRemoteDescription(new RTCSessionDescription(payload));
            let answer = await pc.createAnswer();
            answer = { type: 'answer', sdp: enhanceSdp(answer.sdp) };
            await pc.setLocalDescription(answer);
            socket.emit('signal', { target: sender, payload: answer });
        } else if (payload.candidate) {
            const pc = peerConnections.get(sender);
            if (pc) {
                try { await pc.addIceCandidate(new RTCIceCandidate(payload.candidate)); }
                catch (e) { /* ignore */ }
            }
        }
    }
});

// --- UI utils ---
function updateStatus(text, state) {
    statusText.textContent = text;
    statusIndicator.className = 'status-indicator ' + state;
}

function showError(title, message) {
    errorAlertTitle.textContent = title;
    errorAlertMessage.textContent = message;
    errorAlert.classList.remove('hidden');
}

function hideError() {
    errorAlert.classList.add('hidden');
}

function showSnackbar(message, type = 'join') {
    const snackbar = document.createElement('div');
    snackbar.className = `snackbar ${type}`;
    snackbar.innerHTML = `
        <span class="snackbar-message">${escapeHtml(message)}</span>
        <button class="snackbar-dismiss" title="Dismiss">×</button>
    `;
    snackbar.querySelector('.snackbar-dismiss').addEventListener('click', () => dismissSnackbar(snackbar));
    snackbarContainer.appendChild(snackbar);
    setTimeout(() => dismissSnackbar(snackbar), 5000);
}

function dismissSnackbar(s) {
    if (!s || !s.parentNode) return;
    s.classList.add('fade-out');
    setTimeout(() => s.parentNode && s.parentNode.removeChild(s), 200);
}

async function updateStreamSettings() {
    if (localStream) {
        try {
            const height = parseInt(resolutionSelect.value);
            const fps = parseInt(fpsSelect.value);
            const track = localStream.getVideoTracks()[0];
            if (track) {
                await track.applyConstraints({
                    height: { ideal: height },
                    frameRate: { ideal: fps, max: fps }
                });
                track.contentHint = modeSelect.value;
            }
        } catch (e) { console.log('Could not update track constraints', e); }
    }
    peerConnections.forEach(pc => applyEncodingParametersForPeer(pc));
    updateStreamSummary();
}

function applyPreviewVisibility() {
    if (isPreviewHidden) {
        localVideo.classList.add('hidden');
        localVideo.srcObject = null;
        if (localStream) videoPlaceholder.classList.remove('hidden');
    } else {
        if (localStream) {
            localVideo.srcObject = localStream;
            localVideo.classList.remove('hidden');
            videoPlaceholder.classList.add('hidden');
        }
    }
}

async function applyEncodingParametersForPeer(pc) {
    if (!pc) return;
    const videoSender = pc.getSenders().find(s => s.track && s.track.kind === 'video');
    if (!videoSender) return;
    try {
        const params = videoSender.getParameters();
        if (!params.encodings) params.encodings = [{}];

        const height = parseInt(resolutionSelect.value);
        const fps = parseInt(fpsSelect.value);
        let bitrate;
        switch (height) {
            case 2160: bitrate = fps === 60 ? 45000000 : 30000000; break;
            case 1440: bitrate = fps === 60 ? 25000000 : 18000000; break;
            case 1080: bitrate = fps === 60 ? 15000000 : 10000000; break;
            case 720: bitrate = fps === 60 ? 8000000 : 5000000; break;
            default: bitrate = 5000000;
        }
        params.encodings[0].maxBitrate = bitrate;
        params.encodings[0].networkPriority = 'high';
        params.encodings[0].priority = 'high';
        params.degradationPreference = modeSelect.value === 'detail' ? 'maintain-resolution' : 'maintain-framerate';
        await videoSender.setParameters(params);
    } catch (e) { console.error(e); }
}

function setPreferredCodec(pc) {
    try {
        if (!('getCapabilities' in RTCRtpSender)) return;
        const caps = RTCRtpSender.getCapabilities('video');
        if (!caps) return;
        const preferred = ['video/AV1', 'video/VP9', 'video/H264'];
        const ordered = [];
        const seen = new Set();
        for (const pref of preferred) {
            for (const c of caps.codecs) {
                if (c.mimeType.toLowerCase() === pref.toLowerCase()) {
                    ordered.push(c); seen.add(c);
                }
            }
        }
        for (const c of caps.codecs) if (!seen.has(c)) ordered.push(c);
        pc.getTransceivers().forEach(t => {
            if (t.sender.track && t.sender.track.kind === 'video' && t.setCodecPreferences) {
                t.setCodecPreferences(ordered);
            }
        });
    } catch (e) { console.warn('Codec preference error:', e); }
}

function enhanceSdp(sdp) {
    const lines = sdp.split('\n');
    let opusPayload = null;
    for (const line of lines) {
        if (line.includes('a=rtpmap') && line.toLowerCase().includes('opus')) {
            const ptParts = line.split(' ')[0].split(':');
            if (ptParts.length > 1) { opusPayload = ptParts[1]; break; }
        }
    }
    if (opusPayload) {
        const fmtpIdx = lines.findIndex(l => l.startsWith(`a=fmtp:${opusPayload}`));
        const fmtpParams = 'minptime=10;useinbandfec=1;stereo=1;maxaveragebitrate=510000;cbr=1';
        if (fmtpIdx >= 0) {
            if (!lines[fmtpIdx].includes('stereo=1')) {
                lines[fmtpIdx] = lines[fmtpIdx].trim() + ';' + fmtpParams;
            }
        } else {
            const rtpmapIdx = lines.findIndex(l => l.startsWith(`a=rtpmap:${opusPayload}`));
            if (rtpmapIdx >= 0) lines.splice(rtpmapIdx + 1, 0, `a=fmtp:${opusPayload} ${fmtpParams}`);
        }
    }
    const videoIdx = lines.findIndex(l => l.startsWith('m=video'));
    if (videoIdx >= 0) {
        const next = lines[videoIdx + 1];
        if (!next || !next.startsWith('b=AS:')) lines.splice(videoIdx + 1, 0, 'b=AS:50000');
    }
    const videoMaps = lines.filter(l => l.startsWith('a=rtpmap:') && (l.includes('VP9') || l.includes('H264') || l.includes('AV1')));
    videoMaps.forEach(mapLine => {
        const pt = mapLine.split(':')[1].split(' ')[0];
        const fmtpIdx = lines.findIndex(l => l.startsWith(`a=fmtp:${pt}`));
        const boost = 'x-google-min-bitrate=8000;x-google-start-bitrate=15000';
        if (fmtpIdx >= 0) {
            lines[fmtpIdx] = lines[fmtpIdx].trim() + ';' + boost;
        } else {
            const rtpmapIdx = lines.indexOf(mapLine);
            if (rtpmapIdx >= 0) lines.splice(rtpmapIdx + 1, 0, `a=fmtp:${pt} ${boost}`);
        }
    });
    return lines.join('\n');
}
