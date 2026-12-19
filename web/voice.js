// =============================================================================
// VOICE CHAT MODULE — P2P full-mesh audio.
//
// Our voice state (in voice / muted / deafened) is part of the state app.js
// sends to the server (sendState). Every user_list then drives one rule:
// for each pair of people in voice, the lower sid offers if there's no call
// yet. Calls are P2P, so they keep running while the server sleeps.
// =============================================================================
(() => {
    // --- Voice State ---
    let voiceStream = null;
    const voicePeerConnections = new Map(); // sid -> RTCPeerConnection
    let isInVoice = false;
    let isMuted = false;
    let isDeafened = false;

    // Voice users derived from user_list (sid -> {name, muted, deafened, speaking, isSelf}).
    let voiceUsers = new Map();
    let inVoiceSids = new Set();      // from the latest user_list

    // Audio playback / VAD scaffolding
    let audioCtx = null;
    const gainNodes = new Map();      // sid -> GainNode
    const audioElements = new Map();  // sid -> HTMLAudioElement
    const analysers = new Map();      // sid -> { analyser, dataArray }
    let vadInterval = null;
    const SPEAKING_THRESHOLD = 15;

    // Voice quality
    const QUALITY_KEY = 'excalibur_voice_bitrate';
    let voiceBitrate = parseInt(localStorage.getItem(QUALITY_KEY)) || 128000;

    // --- DOM Elements ---
    const voiceUsersEl = document.getElementById('voiceUsers');
    const voiceToggleBtn = document.getElementById('voiceToggleBtn');
    const voiceMuteBtn = document.getElementById('voiceMuteBtn');
    const voiceDeafenBtn = document.getElementById('voiceDeafenBtn');
    const voiceQualitySelect = document.getElementById('voiceQualitySelect');

    function buttonLabel(button) {
        return button && (button.querySelector('.voice-btn-label') || button.querySelector('.voice-pill-label'));
    }

    function buttonIcon(button) {
        return button && (button.querySelector('.voice-btn-icon') || button.querySelector('.voice-pill-icon'));
    }

    if (voiceQualitySelect) {
        voiceQualitySelect.value = String(voiceBitrate);
        voiceQualitySelect.addEventListener('change', () => {
            voiceBitrate = parseInt(voiceQualitySelect.value) || 128000;
            localStorage.setItem(QUALITY_KEY, String(voiceBitrate));
            voicePeerConnections.forEach(applyVoiceEncodingParams);
            console.log(`Voice bitrate → ${voiceBitrate / 1000} kbps`);
        });
    }

    // --- Event Listeners ---
    voiceToggleBtn.addEventListener('click', () => isInVoice ? leaveVoice() : joinVoice());
    voiceMuteBtn.addEventListener('click', toggleMute);
    voiceDeafenBtn.addEventListener('click', toggleDeafen);

    // --- Join / Leave ---
    async function joinVoice() {
        try {
            voiceStream = await navigator.mediaDevices.getUserMedia({
                audio: {
                    channelCount: 1,
                    echoCancellation: true,
                    noiseSuppression: true,
                    autoGainControl: true,
                    sampleRate: 48000
                }
            });

            isInVoice = true;
            isMuted = false;
            isDeafened = false;

            ensureAudioContext();
            setupLocalVAD();
            startVADPolling();
            updateVoiceUI();

            sendState(); // user_list follows; calls get set up from it
            connectVoicePeers();
        } catch (err) {
            console.error('Failed to join voice:', err);
            if (typeof showError === 'function') {
                showError('Voice Chat Error', `Could not access microphone: ${err.message}`);
            }
        }
    }

    function leaveVoice() {
        if (voiceStream) {
            voiceStream.getTracks().forEach(t => t.stop());
            voiceStream = null;
        }
        voicePeerConnections.forEach(pc => pc.close());
        voicePeerConnections.clear();
        audioElements.forEach(el => { el.srcObject = null; el.remove(); });
        audioElements.clear();
        gainNodes.clear();
        stopVADPolling();
        analysers.clear();

        isInVoice = false;
        isMuted = false;
        isDeafened = false;

        sendState();
        updateVoiceUI();
    }

    function ensureAudioContext() {
        if (!audioCtx) audioCtx = new (window.AudioContext || window.webkitAudioContext)();
        if (audioCtx.state === 'suspended') audioCtx.resume();
    }

    // --- Mute / Deafen ---
    function toggleMute() {
        if (!isInVoice) return;
        isMuted = !isMuted;
        if (voiceStream) voiceStream.getAudioTracks().forEach(t => t.enabled = !isMuted);
        sendState();
        updateVoiceUI();
    }

    function toggleDeafen() {
        if (!isInVoice) return;
        isDeafened = !isDeafened;
        gainNodes.forEach(gain => { gain.gain.value = isDeafened ? 0 : 1; });

        // Auto-mute when deafened, auto-unmute when undeafened.
        if (isDeafened && !isMuted) {
            isMuted = true;
            if (voiceStream) voiceStream.getAudioTracks().forEach(t => t.enabled = false);
        } else if (!isDeafened && isMuted) {
            isMuted = false;
            if (voiceStream) voiceStream.getAudioTracks().forEach(t => t.enabled = true);
        }

        sendState();
        updateVoiceUI();
    }

    // --- Peer connection helpers ---
    function createVoicePeerConnection(peerSid) {
        const pc = new RTCPeerConnection(
            typeof window._buildIceConfig === 'function' ? window._buildIceConfig() : undefined
        );
        if (voiceStream) {
            voiceStream.getTracks().forEach(track => pc.addTrack(track, voiceStream));
        }
        pc.onicecandidate = (event) => {
            if (event.candidate) {
                socket.emit('voice_signal', {
                    target: peerSid,
                    payload: JSON.stringify({ candidate: event.candidate })
                });
            }
        };
        pc.ontrack = (event) => {
            playRemoteVoiceAudio(peerSid, event.streams[0]);
        };
        pc.onconnectionstatechange = () => {
            if (pc.connectionState !== 'failed') return;
            cleanupVoicePeer(peerSid);
            connectVoicePeers(); // re-offer if they're still in voice
        };
        voicePeerConnections.set(peerSid, pc);
        return pc;
    }

    async function createVoiceOffer(peerSid) {
        // Idempotent — tear down any stale PC first.
        cleanupVoicePeer(peerSid);
        const pc = createVoicePeerConnection(peerSid);
        try {
            let offer = await pc.createOffer();
            offer = { type: 'offer', sdp: enhanceVoiceSdp(offer.sdp) };
            await pc.setLocalDescription(offer);
            socket.emit('voice_signal', { target: peerSid, payload: JSON.stringify(offer) });
            setTimeout(() => applyVoiceEncodingParams(pc), 500);
        } catch (e) {
            console.error('Voice offer error:', e);
        }
    }

    async function handleVoiceOffer(senderSid, offer) {
        // Idempotent — replace any stale PC for this sender.
        cleanupVoicePeer(senderSid);
        const pc = createVoicePeerConnection(senderSid);
        try {
            await pc.setRemoteDescription(new RTCSessionDescription(offer));
            let answer = await pc.createAnswer();
            answer = { type: 'answer', sdp: enhanceVoiceSdp(answer.sdp) };
            await pc.setLocalDescription(answer);
            socket.emit('voice_signal', { target: senderSid, payload: JSON.stringify(answer) });
            setTimeout(() => applyVoiceEncodingParams(pc), 500);
        } catch (e) {
            console.error('Voice answer error:', e);
        }
    }

    function cleanupVoicePeer(sid) {
        const pc = voicePeerConnections.get(sid);
        if (pc) {
            pc.close();
            voicePeerConnections.delete(sid);
        }
        const el = audioElements.get(sid);
        if (el) {
            el.srcObject = null;
            el.remove();
            audioElements.delete(sid);
        }
        gainNodes.delete(sid);
        analysers.delete(sid);
    }

    // --- Remote audio playback (gain-controlled) ---
    function playRemoteVoiceAudio(peerSid, stream) {
        const existingEl = audioElements.get(peerSid);
        if (existingEl) {
            existingEl.srcObject = null;
            existingEl.remove();
        }
        ensureAudioContext();

        const source = audioCtx.createMediaStreamSource(stream);
        const gain = audioCtx.createGain();
        gain.gain.value = isDeafened ? 0 : 1;
        source.connect(gain);
        gain.connect(audioCtx.destination);
        gainNodes.set(peerSid, gain);

        const remoteAnalyser = audioCtx.createAnalyser();
        remoteAnalyser.fftSize = 256;
        remoteAnalyser.smoothingTimeConstant = 0.3;
        source.connect(remoteAnalyser);
        analysers.set(peerSid, {
            analyser: remoteAnalyser,
            dataArray: new Uint8Array(remoteAnalyser.frequencyBinCount)
        });

        // Hidden audio element keeps the stream alive in some browsers.
        const audio = document.createElement('audio');
        audio.srcObject = stream;
        audio.autoplay = false;
        audio.style.display = 'none';
        document.body.appendChild(audio);
        audioElements.set(peerSid, audio);
    }

    // --- SDP enhancement (Opus stereo=0 for voice; bitrate cap covers max option) ---
    function enhanceVoiceSdp(sdp) {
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
            const fmtpParams = 'minptime=10;useinbandfec=1;stereo=0;maxaveragebitrate=256000;cbr=1';
            if (fmtpIdx >= 0) {
                if (!lines[fmtpIdx].includes('maxaveragebitrate=')) {
                    lines[fmtpIdx] = `a=fmtp:${opusPayload} ${fmtpParams}`;
                }
            } else {
                const rtpmapIdx = lines.findIndex(l => l.startsWith(`a=rtpmap:${opusPayload}`));
                if (rtpmapIdx >= 0) lines.splice(rtpmapIdx + 1, 0, `a=fmtp:${opusPayload} ${fmtpParams}`);
            }
        }
        return lines.join('\n');
    }

    async function applyVoiceEncodingParams(pc) {
        const audioSender = pc.getSenders().find(s => s.track && s.track.kind === 'audio');
        if (!audioSender) return;
        try {
            const params = audioSender.getParameters();
            if (!params.encodings) params.encodings = [{}];
            params.encodings[0].maxBitrate = voiceBitrate;
            params.encodings[0].networkPriority = 'high';
            params.encodings[0].priority = 'high';
            await audioSender.setParameters(params);
        } catch (e) {
            console.warn('Voice encoding params error:', e);
        }
    }

    // --- Socket: voice signaling ---
    socket.on('voice_signal', async ({ sender, payload }) => {
        if (!isInVoice) return;
        let data;
        try { data = typeof payload === 'string' ? JSON.parse(payload) : payload; }
        catch (e) { return; }

        if (data.type === 'offer') {
            await handleVoiceOffer(sender, data);
        } else if (data.type === 'answer') {
            const pc = voicePeerConnections.get(sender);
            if (pc && pc.signalingState === 'have-local-offer') {
                await pc.setRemoteDescription(new RTCSessionDescription(data));
            }
        } else if (data.candidate) {
            const pc = voicePeerConnections.get(sender);
            if (pc) {
                try { await pc.addIceCandidate(new RTCIceCandidate(data.candidate)); }
                catch (e) { /* ignore */ }
            }
        }
    });

    // One rule: every pair in voice has a call; the lower sid makes the offer.
    function connectVoicePeers() {
        if (!isInVoice || !voiceStream) return;
        inVoiceSids.forEach(sid => {
            if (sid !== socket.id && socket.id < sid && !voicePeerConnections.has(sid)) {
                createVoiceOffer(sid);
            }
        });
    }

    socket.on('user_list', ({ users = [] }) => {
        inVoiceSids = new Set(users.filter(u => u.in_voice).map(u => u.sid));

        // Hang up on people who left voice. Someone missing from the list
        // entirely may just not be back yet after the server woke up: keep
        // that call while it's alive (peer_left / a failed link end it).
        const listed = new Set(users.map(u => u.sid));
        voicePeerConnections.forEach((_, sid) => {
            if (listed.has(sid) && !inVoiceSids.has(sid)) cleanupVoicePeer(sid);
        });
        connectVoicePeers();

        // Rebuild voiceUsers from the list, preserving local 'speaking' state.
        const newMap = new Map();
        users.forEach(u => {
            if (!u.in_voice) return;
            const prev = voiceUsers.get(u.sid);
            newMap.set(u.sid, {
                name: u.name,
                muted: !!u.muted,
                deafened: !!u.deafened,
                speaking: prev ? prev.speaking : false,
                isSelf: u.sid === socket.id
            });
        });
        voiceUsers = newMap;
        renderVoiceUsers();
    });

    socket.on('peer_left', ({ sid }) => cleanupVoicePeer(sid));

    // --- UI ---
    function updateVoiceUI() {
        if (isInVoice) {
            voiceToggleBtn.classList.add('active');
            const label = buttonLabel(voiceToggleBtn);
            const icon = buttonIcon(voiceToggleBtn);
            if (label) label.textContent = 'Leave';
            if (icon) icon.textContent = 'call_end';
            voiceMuteBtn.classList.remove('hidden');
            voiceDeafenBtn.classList.remove('hidden');
        } else {
            voiceToggleBtn.classList.remove('active');
            const label = buttonLabel(voiceToggleBtn);
            const icon = buttonIcon(voiceToggleBtn);
            if (label) label.textContent = 'Join voice';
            if (icon) icon.textContent = 'mic';
            voiceMuteBtn.classList.add('hidden');
            voiceDeafenBtn.classList.add('hidden');
        }

        if (isMuted) {
            voiceMuteBtn.classList.add('muted');
            const icon = buttonIcon(voiceMuteBtn);
            if (icon) icon.textContent = 'mic_off';
            voiceMuteBtn.title = 'Unmute';
        } else {
            voiceMuteBtn.classList.remove('muted');
            const icon = buttonIcon(voiceMuteBtn);
            if (icon) icon.textContent = 'mic';
            voiceMuteBtn.title = 'Mute';
        }

        if (isDeafened) {
            voiceDeafenBtn.classList.add('deafened');
            const icon = buttonIcon(voiceDeafenBtn);
            if (icon) icon.textContent = 'headset_off';
            voiceDeafenBtn.title = 'Undeafen';
        } else {
            voiceDeafenBtn.classList.remove('deafened');
            const icon = buttonIcon(voiceDeafenBtn);
            if (icon) icon.textContent = 'headphones';
            voiceDeafenBtn.title = 'Deafen';
        }

        renderVoiceUsers();
    }

    function renderVoiceUsers() {
        if (voiceUsersEl) {
            voiceUsersEl.innerHTML = '';
            voiceUsers.forEach((user, sid) => {
                const item = document.createElement('div');
                item.className = 'voice-user-item' + (user.speaking ? ' speaking' : '');
                item.dataset.sid = sid;

                const iconClass = user.muted ? 'voice-user-icon muted' : 'voice-user-icon';
                const iconName = user.muted ? 'mic_off' : 'mic';
                const selfLabel = user.isSelf ? '<span class="voice-user-self">(You)</span>' : '';

                let statusIcons = '';
                if (user.muted) statusIcons += '<span class="material-symbols-rounded voice-user-status-icon muted-icon" title="Muted">mic_off</span>';
                if (user.deafened) statusIcons += '<span class="material-symbols-rounded voice-user-status-icon deafened-icon" title="Deafened">headset_off</span>';

                item.innerHTML = `
                    <span class="${iconClass}"><span class="material-symbols-rounded">${iconName}</span></span>
                    <span class="voice-user-name">${user.name || 'Unknown'} ${selfLabel}</span>
                    ${statusIcons}
                `;
                voiceUsersEl.appendChild(item);
            });
        }
        syncFriendRows();
    }

    function syncFriendRows() {
        document.querySelectorAll('.friend-row').forEach(row => {
            const user = voiceUsers.get(row.dataset.userId);
            row.classList.toggle('in-voice', !!user);
            row.classList.toggle('speaking', !!user && user.speaking);
            row.classList.toggle('muted', !!user && user.muted);
            row.classList.toggle('deafened', !!user && user.deafened);

            const badge = row.querySelector('.friend-voice-badge');
            if (!badge) return;
            if (!user) {
                badge.textContent = '';
            } else if (user.speaking) {
                badge.textContent = 'talking';
            } else if (user.deafened) {
                badge.textContent = 'deafened';
            } else if (user.muted) {
                badge.textContent = 'mic muted';
            } else {
                badge.textContent = 'in voice';
            }
        });
    }

    // --- Lifecycle hooks ---

    // Called by app.js leaveRoom() — fully reset.
    window._cleanupVoiceOnLeave = () => {
        if (isInVoice) leaveVoice();
        voiceUsers.clear();
        inVoiceSids.clear();
        renderVoiceUsers();
    };

    // Read by app.js and sent inside join_room, so a restarted server knows
    // we're in voice without tearing down calls that are still working.
    window._voiceState = () => ({
        in_voice: isInVoice && !!voiceStream,
        muted: isMuted,
        deafened: isDeafened
    });

    // --- Voice Activity Detection ---
    function setupLocalVAD() {
        if (!voiceStream) return;
        ensureAudioContext();
        const source = audioCtx.createMediaStreamSource(voiceStream);
        const analyser = audioCtx.createAnalyser();
        analyser.fftSize = 256;
        analyser.smoothingTimeConstant = 0.3;
        source.connect(analyser);
        analysers.set(socket.id, {
            analyser,
            dataArray: new Uint8Array(analyser.frequencyBinCount)
        });
    }

    function startVADPolling() {
        if (vadInterval) clearInterval(vadInterval);
        vadInterval = setInterval(() => {
            analysers.forEach(({ analyser, dataArray }, sid) => {
                analyser.getByteFrequencyData(dataArray);
                let sum = 0;
                for (let i = 0; i < dataArray.length; i++) sum += dataArray[i];
                const avg = sum / dataArray.length;
                const isSpeaking = avg > SPEAKING_THRESHOLD;

                const user = voiceUsers.get(sid);
                if (user && user.speaking !== isSpeaking) {
                    user.speaking = isSpeaking;
                    const el = voiceUsersEl && voiceUsersEl.querySelector(`[data-sid="${sid}"]`);
                    if (el) el.classList.toggle('speaking', isSpeaking);
                    syncFriendRows();
                }
            });
        }, 100);
    }

    function stopVADPolling() {
        if (vadInterval) {
            clearInterval(vadInterval);
            vadInterval = null;
        }
    }
})();
