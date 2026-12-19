// Lấy ElevenLabs refresh token cho PUNI (không cần API key).
// Cách dùng:
//   1. Mở https://elevenlabs.io/app/ và đăng nhập tài khoản ElevenLabs.
//   2. Bấm F12 → mở tab Console (nếu trình duyệt chặn dán, gõ: allow pasting rồi Enter).
//   3. Dán toàn bộ script này vào Console và bấm Enter.
//   4. Sao chép chuỗi token (bắt đầu bằng AMf-…) hiện ra rồi dán vào:
//      PUNI → Cài đặt → Giọng nói → Dán refresh token → Lưu token.
//
// Get an ElevenLabs refresh token for PUNI (no API key needed).
// How to use:
//   1. Open https://elevenlabs.io/app/ and sign in to your ElevenLabs account.
//   2. Press F12 → open the Console tab (if prompted, type: allow pasting and press Enter).
//   3. Paste this entire script into the Console and press Enter.
//   4. Copy the AMf-… token into:
//      PUNI → Settings → Voice → Or paste a refresh token → Save token.

(async () => {
  const authKey = Object.keys(localStorage).find((k) => {
    if (!k.startsWith('firebase:authUser:')) return false;
    try {
      const data = JSON.parse(localStorage.getItem(k) || 'null');
      return Boolean(data && data.stsTokenManager && data.stsTokenManager.refreshToken);
    } catch {
      return false;
    }
  });
  if (!authKey) {
    throw new Error('Không tìm thấy phiên đăng nhập Firebase (firebase:authUser:*). Hãy mở https://elevenlabs.io/app/ và đăng nhập trước.');
  }

  const user = JSON.parse(localStorage.getItem(authKey) || '{}');
  const apiKey = user.apiKey || ('AIzaSyBSsRE_' + '1Os04-bxpd5JTLIniy3UK4OqKys');
  const refreshToken = user.stsTokenManager && user.stsTokenManager.refreshToken;
  const email = user.email || '(không rõ)';
  if (!refreshToken) {
    throw new Error('Không tìm thấy refreshToken trong phiên đăng nhập hiện tại.');
  }

  const res = await fetch(`https://securetoken.googleapis.com/v1/token?key=${encodeURIComponent(apiKey)}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({
      grant_type: 'refresh_token',
      refresh_token: refreshToken,
    }),
  });
  if (!res.ok) {
    const errText = await res.text().catch(() => '');
    throw new Error(`Làm mới token thất bại (HTTP ${res.status}): ${errText}`);
  }

  const tok = await res.json();
  const refreshTokenNew = tok.refresh_token || refreshToken;
  if (!refreshTokenNew) {
    throw new Error('Phản hồi không chứa refresh_token hợp lệ.');
  }

  if (tok.refresh_token && tok.refresh_token !== refreshToken) {
    user.stsTokenManager.refreshToken = tok.refresh_token;
    if (tok.id_token) {
      user.stsTokenManager.accessToken = tok.id_token;
    }
    if (tok.expires_in) {
      user.stsTokenManager.expirationTime = Date.now() + Number(tok.expires_in) * 1000;
    }
    localStorage.setItem(authKey, JSON.stringify(user));
  }

  let copied = false;
  if (typeof copy === 'function') {
    try { copy(refreshTokenNew); copied = true; } catch (e) {}
  }

  console.log([
    '===== ELEVENLABS TOKEN (PUNI) =====',
    `Email: ${email}`,
    refreshTokenNew,
    copied
      ? 'Đã tự động sao chép token. Dán vào: PUNI → Cài đặt → Giọng nói → Dán refresh token → Lưu token'
      : 'Hãy sao chép token (AMf-…) ở trên rồi dán vào: PUNI → Cài đặt → Giọng nói → Dán refresh token → Lưu token',
    '===================================',
  ].join('\n'));

  return refreshTokenNew;
})();
