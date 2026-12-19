// =============================================================================
// 8-BIT RETRO MODE EASTER EGG — Click brand 5 times to toggle retro mode
// =============================================================================
(() => {
    let clickCount = 0;
    let lastClickTime = 0;
    const CLICK_THRESHOLD = 5;
    const CLICK_TIMEOUT = 2000; // Reset if no click within 2 seconds

    // Find all brand elements (sidebar + welcome screen title)
    const brandElements = document.querySelectorAll('.brand, .welcome-title');

    brandElements.forEach(brandEl => {
        brandEl.style.cursor = 'pointer';
        brandEl.title = '🎮'; // Subtle hint

        brandEl.addEventListener('click', (e) => {
            const now = Date.now();

            // Reset counter if too much time passed
            if (now - lastClickTime > CLICK_TIMEOUT) {
                clickCount = 0;
            }

            lastClickTime = now;
            clickCount++;

            if (clickCount >= CLICK_THRESHOLD) {
                document.body.classList.toggle('retro-mode');
                clickCount = 0;

                // Visual feedback
                const isRetro = document.body.classList.contains('retro-mode');
                console.log(isRetro ? '🎮 8-BIT MODE ACTIVATED!' : '✨ Modern mode restored');
            }
        });
    });
})();
