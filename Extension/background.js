// Машинные коды ошибок: контент-скрипт ветвится по ним вместо поиска
// подстрок в тексте сообщения.
const ERR_TIMEOUT = 'timeout';
const ERR_NETWORK = 'network';
const ERR_BAD_RESPONSE = 'bad_response';

// Сервер отвечает сразу после постановки в очередь, поэтому 20 секунд —
// щедрый таймаут; прежние 10 минут бессмысленны.
const REQUEST_TIMEOUT_MS = 20000;
// Мягкий повтор: сервер может быть ещё в процессе запуска после открытия
// приложения, одна дополнительная попытка через секунду закрывает этот случай.
const MAX_ATTEMPTS = 2;
const RETRY_DELAY_MS = 1000;

function codedError(code, message) {
    const error = new Error(message);
    error.code = code;
    return error;
}

function isNetworkError(error) {
    if (!error) return false;
    return error.name === 'TypeError' ||
        /Failed to fetch|NetworkError|ERR_NETWORK|ECONNREFUSED/i.test(error.message || '');
}

// Проверка hostname, а не подстроки: tab.url.includes('youtube.com')
// матчил и youtube.com.evil.com, и cookie с другого сайта утекли бы в
// заголовок запроса. m./www./studio. поддомены покрывает суффикс
// '.youtube.com', а youtube.com без поддомена — точное сравнение.
function isYouTubeUrl(urlString) {
    if (!urlString) return false;
    try {
        const hostname = new URL(urlString).hostname;
        return hostname === 'youtube.com' || hostname.endsWith('.youtube.com');
    } catch {
        return false;
    }
}

chrome.runtime.onMessage.addListener((request, sender, sendResponse) => {
    if (request.action === 'DOWNLOAD_VIDEO') {
        handleDownload(request.videoUrl, sender.tab && sender.tab.id)
            .then(out => {
                // Поля ответа сервера (success/message/id/...) плюс сведения
                // о cookie — контент-скрипт предупреждает, если авторизационных
                // cookie нет и приватное видео может не скачаться.
                sendResponse({
                    ...out.result,
                    cookiesFound: out.cookiesFound,
                    hasAuth: out.hasAuth
                });
            })
            .catch(error => {
                console.error('Download error:', error && error.message);
                sendResponse({
                    success: false,
                    error: (error && error.message) || 'Неизвестная ошибка',
                    code: (error && error.code) || null
                });
            });
        return true;
    }

    if (request.action === 'CHECK_SERVER') {
        // Проверка по переданному URL (кнопка «Проверить соединение» в popup)
        // или по сохранённому настройкам.
        checkServerHealth(request.serverUrl)
            .then(result => sendResponse({ success: result.healthy, version: result.version }))
            .catch(error => sendResponse({ success: false, error: error.message }));
        return true;
    }

});

const SETTINGS_KEYS = ['serverUrl', 'sendCookies'];

async function getSettings() {
    return new Promise(resolve => {
        chrome.storage.local.get(SETTINGS_KEYS, (result) => {
            // Одноразовая миграция со storage.sync (версии 1.5 и раньше):
            // localhost-адрес специфичен для устройства, храним в local.
            if (result.serverUrl === undefined && result.sendCookies === undefined) {
                chrome.storage.sync.get(SETTINGS_KEYS, (legacy) => {
                    if (legacy.serverUrl !== undefined || legacy.sendCookies !== undefined) {
                        chrome.storage.local.set(legacy, () => {
                            chrome.storage.sync.remove(SETTINGS_KEYS);
                        });
                        resolve({
                            serverUrl: legacy.serverUrl || 'http://localhost:8080',
                            sendCookies: legacy.sendCookies !== false
                        });
                    } else {
                        resolve({
                            serverUrl: 'http://localhost:8080',
                            sendCookies: true
                        });
                    }
                });
            } else {
                resolve({
                    serverUrl: result.serverUrl || 'http://localhost:8080',
                    sendCookies: result.sendCookies !== false
                });
            }
        });
    });
}

async function getYouTubeCookies(tabId) {
    return new Promise((resolve, reject) => {
        chrome.tabs.get(tabId, (tab) => {
            if (chrome.runtime.lastError) {
                reject(new Error(chrome.runtime.lastError.message));
                return;
            }
            if (!isYouTubeUrl(tab.url)) {
                reject(new Error('Not a YouTube tab'));
                return;
            }

            const urls = [
                'https://www.youtube.com/',
                'https://m.youtube.com/',
                'https://studio.youtube.com/'
            ];

            const fetches = urls.map(u => new Promise(res => {
                chrome.cookies.getAll({ url: u }, (cookies) => {
                    if (chrome.runtime.lastError) {
                        console.warn(`Error getting cookies for ${u}:`, chrome.runtime.lastError);
                        res([]);
                    } else {
                        res(cookies || []);
                    }
                });
            }));

            Promise.all(fetches)
                .then(results => {
                    const allCookies = results.flat();
                    // Дедупликация по имени: cookie уходит одной строкой
                    // Name=Value; Name=Value, и дубли одного имени с разными
                    // значениями (разные domain/path) ломают авторизацию —
                    // принимающий парсер может взять не то значение.
                    // Остаётся первое вхождение.
                    const seen = new Set();
                    const uniqueCookies = [];
                    for (const c of allCookies) {
                        if (!seen.has(c.name)) {
                            seen.add(c.name);
                            uniqueCookies.push(c);
                        }
                    }

                    const hasAuth = uniqueCookies.some(c =>
                        c.name === 'SAPISID' ||
                        c.name === '__Secure-3PSID' ||
                        c.name === 'SSID'
                    );
                    if (!hasAuth) {
                        console.warn('No authentication cookies (SAPISID / __Secure-3PSID / SSID) found. Private and age-restricted videos will not be downloadable.');
                    }

                    // Значения уходят в HTTP-заголовок X-YouTube-Cookies, поэтому
                    // оставляем только печатные ASCII: не-ASCII значение ломает
                    // заголовок, и fetch падает с маскирующейся сетевой ошибкой.
                    const SAFE_VALUE = /^[\x21-\x7E]+$/;
                    const usable = uniqueCookies.filter(c => c.value && SAFE_VALUE.test(c.value));
                    if (usable.length < uniqueCookies.length) {
                        console.warn(`Skipped ${uniqueCookies.length - usable.length} cookie(s) with unsafe values.`);
                    }

                    const cookieString = usable
                        .map(c => `${c.name}=${c.value}`)
                        .join('; ');

                    resolve({
                        cookieString,
                        rawCookies: uniqueCookies,
                        hasAuth
                    });
                })
                .catch(reject);
        });
    });
}

async function handleDownload(videoUrl, tabId) {
    const settings = await getSettings();
    const serverUrl = settings.serverUrl;

    let youTubeCookies = null;
    if (settings.sendCookies) {
        try {
            youTubeCookies = await getYouTubeCookies(tabId);
        } catch (cookieError) {
            console.warn('Could not get YouTube cookies:', cookieError.message);
        }
    }
    const cookieString = (youTubeCookies && youTubeCookies.cookieString) || '';

    const result = await postDownload(serverUrl, videoUrl, cookieString);

    return {
        result,
        cookiesFound: Boolean(cookieString),
        hasAuth: Boolean(youTubeCookies && youTubeCookies.hasAuth)
    };
}

// POST /api/download с таймаутом и одним мягким повтором при сетевой ошибке.
// Cookie передаётся заголовком X-YouTube-Cookies (сервер отдаёт ему приоритет),
// в теле остаётся только URL — так cookie не «утекает» вместе с телом запроса.
async function postDownload(serverUrl, videoUrl, cookieString) {
    const headers = {
        'Content-Type': 'application/json',
        'Accept': 'application/json'
    };
    if (cookieString) {
        headers['X-YouTube-Cookies'] = cookieString;
    }

    let lastNetworkError = null;
    for (let attempt = 1; attempt <= MAX_ATTEMPTS; attempt++) {
        const controller = new AbortController();
        const timeoutId = setTimeout(() => controller.abort(), REQUEST_TIMEOUT_MS);

        try {
            const response = await fetch(`${serverUrl}/api/download`, {
                method: 'POST',
                headers,
                body: JSON.stringify({ url: videoUrl }),
                signal: controller.signal
            });

            clearTimeout(timeoutId);

            if (!response.ok) {
                const errorText = await response.text().catch(() => '');
                console.error('Server error response:', errorText);

                if (response.status === 403) {
                    throw codedError('http_403', 'Сервер отклонил запрос: ' + errorText);
                }
                if (response.status === 404) {
                    throw codedError('http_404', 'Сервер не найден. Проверьте URL сервера в настройках расширения.');
                }
                if (response.status >= 500) {
                    throw codedError('http_5xx', 'Ошибка сервера: ' + errorText);
                }
                throw codedError('http_' + response.status, `HTTP ${response.status}: ${errorText}`);
            }

            try {
                return await response.json();
            } catch {
                throw codedError(ERR_BAD_RESPONSE, 'Сервер ответил некорректным ответом.');
            }
        } catch (error) {
            clearTimeout(timeoutId);

            if (error.name === 'AbortError') {
                throw codedError(ERR_TIMEOUT,
                    `Сервер не ответил в течение ${REQUEST_TIMEOUT_MS / 1000} секунд.`);
            }
            if (isNetworkError(error)) {
                lastNetworkError = error;
                if (attempt < MAX_ATTEMPTS) {
                    console.warn(`Network error, retrying (${attempt}/${MAX_ATTEMPTS - 1}):`, error.message);
                    await new Promise(resolve => setTimeout(resolve, RETRY_DELAY_MS));
                    continue;
                }
                throw codedError(ERR_NETWORK,
                    `Не удалось подключиться к серверу ${serverUrl}: ${error.message}`);
            }
            throw error; // коды http_* и прочие — без повторов
        }
    }
}

async function checkServerHealth(serverUrlOverride) {
    try {
        const settings = await getSettings();
        const serverUrl = (serverUrlOverride || settings.serverUrl || 'http://localhost:8080')
            .trim().replace(/\/+$/, '');

        const controller = new AbortController();
        const timeoutId = setTimeout(() => controller.abort(), 5000);

        const response = await fetch(`${serverUrl}/api/download/health`, {
            method: 'GET',
            headers: { 'Accept': 'application/json' },
            signal: controller.signal
        });

        clearTimeout(timeoutId);
        if (!response.ok) {
            return { healthy: false };
        }

        // Версия yt-dlp — справочно, ошибки игнорируем.
        let version = null;
        try {
            const versionController = new AbortController();
            const versionTimeout = setTimeout(() => versionController.abort(), 5000);
            const versionResponse = await fetch(`${serverUrl}/api/download/version`, {
                method: 'GET',
                headers: { 'Accept': 'text/plain' },
                signal: versionController.signal
            });
            clearTimeout(versionTimeout);
            if (versionResponse.ok) {
                version = (await versionResponse.text()).trim() || null;
            }
        } catch (versionError) {
            console.warn('Could not get yt-dlp version:', versionError.message);
        }

        return { healthy: true, version };
    } catch (error) {
        console.error('Server health check failed:', error);
        return { healthy: false };
    }
}

chrome.runtime.onInstalled.addListener((details) => {
    if (details.reason === 'install') {
        chrome.runtime.openOptionsPage();
    }
});
