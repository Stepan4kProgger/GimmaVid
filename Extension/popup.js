// B5: локальный (loopback) адрес сервера – тот же проверку делает
// background.js перед отправкой заголовка X-YouTube-Cookies (cookie уходят
// на сервер только если адрес локальный). Дублирование намеренное: popup и
// background – разные контексты MV3 без общего модуля.
function isLoopbackUrl(urlString) {
    if (!urlString) return false;
    try {
        const hostname = new URL(urlString).hostname;
        return hostname === 'localhost'
            || hostname === '127.0.0.1'
            || hostname === '[::1]'
            || hostname === '::1';
    } catch {
        return false;
    }
}

document.addEventListener('DOMContentLoaded', function() {
    const form = document.getElementById('settingsForm');
    const serverUrlInput = document.getElementById('serverUrl');
    const sendCookiesCheckbox = document.getElementById('sendCookies');
    const saveBtn = document.getElementById('saveBtn');
    const testBtn = document.getElementById('testBtn');
    const statusDiv = document.getElementById('status');
    const cookieStatusDiv = document.getElementById('cookieStatus');
    const cookieHint = document.getElementById('cookieHint');
    const urlError = document.getElementById('urlError');
    const connChip = document.getElementById('connChip');
    const connText = document.getElementById('connText');
    const unsavedMark = document.getElementById('unsavedMark');

    // Snapshot of the last saved values – used for the "unsaved changes"
    // marker. The popup closes silently; without this marker an edited but
    // unsaved URL/toggle would be lost without any hint.
    let savedSnapshot = null;
    let cookiesMissing = false;

    function currentValues() {
        return {
            serverUrl: serverUrlInput.value.trim(),
            sendCookies: sendCookiesCheckbox.checked
        };
    }

    function refreshUnsavedMark() {
        if (!savedSnapshot) {
            unsavedMark.classList.remove('show');
            return;
        }
        const cur = currentValues();
        const dirty = cur.serverUrl !== savedSnapshot.serverUrl
            || cur.sendCookies !== savedSnapshot.sendCookies;
        unsavedMark.classList.toggle('show', dirty);
    }

    function markSaved() {
        savedSnapshot = currentValues();
        refreshUnsavedMark();
    }

    // Inline URL validation: red border + short message while typing /
    // on blur; the full check on save stays as before.
    function validateUrl() {
        const v = serverUrlInput.value.trim();
        const bad = v !== ''
            && !v.startsWith('http://') && !v.startsWith('https://');
        serverUrlInput.classList.toggle('invalid', bad);
        urlError.classList.toggle('show', bad);
        return !bad;
    }

    serverUrlInput.addEventListener('input', function() {
        validateUrl();
        refreshUnsavedMark();
    });
    serverUrlInput.addEventListener('blur', validateUrl);
    sendCookiesCheckbox.addEventListener('change', function() {
        updateHint();
        refreshUnsavedMark();
    });

    // Загружаем сохраненные настройки из local-хранилища.
    // Для старых версий расширения (до 1.6) – разовый запасной источник
    // из sync-хранилища; миграцию выполняет background.
    chrome.storage.local.get(['serverUrl', 'sendCookies'], function(result) {
        if (result.serverUrl === undefined && result.sendCookies === undefined) {
            chrome.storage.sync.get(['serverUrl', 'sendCookies'], applySettings);
        } else {
            applySettings(result);
        }
    });

    function applySettings(result) {
        serverUrlInput.value = result.serverUrl || 'http://localhost:8080';
        // По умолчанию передача cookie включена
        sendCookiesCheckbox.checked = result.sendCookies !== false;
        markSaved();
        validateUrl();
        updateHint();
    }

    // Контекстная подсказка: показывается, только когда cookie-файлы
    // выключены ИЛИ вход в YouTube не найден – в остальных случаях блок
    // молчит и не шумит при каждом открытии.
    function updateHint() {
        const show = !sendCookiesCheckbox.checked || cookiesMissing;
        cookieHint.classList.toggle('show', show);
    }

    // Проверка авторизационных cookie YouTube (SAPISID / __Secure-3PSID / SSID);
    // статус встроен в строку toggle.
    function checkYouTubeAuth() {
        // Тот же список живёт в background.js (getYouTubeCookies);
        // совпадение наборов закреплено tools/tests/extension_contracts.test.js (D5).
        const urls = [
            'https://www.youtube.com/',
            'https://m.youtube.com/',
            'https://studio.youtube.com/'
        ];

        Promise.all(urls.map(u => new Promise(resolve => {
            chrome.cookies.getAll({ url: u }, function(cookies) {
                if (chrome.runtime.lastError) {
                    resolve([]);
                } else {
                    resolve(cookies || []);
                }
            });
        }))).then(function(allCookies) {
            const hasAuth = allCookies.flat().some(c =>
                c.name === 'SAPISID' ||
                c.name === '__Secure-3PSID' ||
                c.name === 'SSID'
            );

            cookiesMissing = !hasAuth;
            if (hasAuth) {
                cookieStatusDiv.textContent = 'Вход в YouTube найден – приватные видео доступны.';
                cookieStatusDiv.className = 'cookie-inline ok';
            } else {
                cookieStatusDiv.textContent = 'Вход в YouTube не найден – приватные видео недоступны.';
                cookieStatusDiv.className = 'cookie-inline missing';
            }
            updateHint();
        });
    }

    // Индикатор соединения: цветная точка + короткие слова под полем URL.
    function setChip(state, text) {
        connChip.classList.remove('ok', 'error');
        if (state !== 'checking') connChip.classList.add(state);
        connText.textContent = text;
    }

    // Проверка соединения. withDetails=false – «тихий» режим: обновляется
    // только чип (автопроверка при открытии popup, большой блок не мешает);
    // withDetails=true – результат также в большом блоке статуса (кнопка
    // «Проверить соединение»). onDone вызывается в любом случае.
    function checkServer(serverUrlOverride, withDetails, onDone) {
        if (withDetails) setChip('checking', 'Проверка соединения…');
        // withVersion – версия yt-dlp нужна только в большом блоке статуса;
        // в «тихом» режиме background не делает лишний запрос (см. D2).
        chrome.runtime.sendMessage({ action: 'CHECK_SERVER', serverUrl: serverUrlOverride, withVersion: withDetails }, function(response) {
            try {
                if (chrome.runtime.lastError) {
                    setChip('error', 'Сервер недоступен');
                    if (withDetails) {
                        showStatus('Ошибка расширения: ' + chrome.runtime.lastError.message, 'error');
                    }
                } else if (response.success) {
                    setChip('ok', 'Сервер работает');
                    if (withDetails) {
                        let message = 'Сервер доступен и работает.';
                        if (response.version) {
                            message += '\nВерсия yt-dlp: ' + response.version;
                        }
                        message += '\n\nПримечание: скачивание видео может занимать несколько минут.';
                        showStatus(message, 'success');
                    }
                } else {
                    setChip('error', 'Сервер недоступен');
                    if (withDetails) {
                        showStatus('Сервер недоступен: ' + (response.error || 'не удалось подключиться') +
                            '\n\nПроверьте, что приложение GimmaVid запущено, а сервер включён в расширенных настройках.', 'error');
                    }
                }
            } finally {
                if (onDone) onDone();
            }
        });
    }

    // Сохранение настроек (submit – по кнопке и по Enter в поле URL).
    form.addEventListener('submit', function(e) {
        e.preventDefault();
        const serverUrl = serverUrlInput.value.trim();
        const sendCookies = sendCookiesCheckbox.checked;

        if (!serverUrl) {
            showStatus('Введите URL сервера', 'error');
            return;
        }

        // Проверяем формат URL
        if (!serverUrl.startsWith('http://') && !serverUrl.startsWith('https://')) {
            validateUrl();
            showStatus('URL должен начинаться с http:// или https://', 'error');
            return;
        }

        // B5: cookie уходят серверу только при локальном адресе –
        // предупреждаем сразу, чтобы пользователь не удивлялся, почему
        // с не-локальным serverUrl не скачиваются приватные видео.
        const cookieBlockedByRemote = sendCookies && !isLoopbackUrl(serverUrl);

        saveBtn.disabled = true;
        chrome.storage.local.set({
            serverUrl: serverUrl,
            sendCookies: sendCookies
        }, function() {
            saveBtn.disabled = false;
            markSaved();
            let message = 'Настройки сохранены!';
            if (!sendCookies) {
                message += '\n\nВнимание: передача cookie отключена. Вы не сможете скачивать приватные и возрастные видео.';
            } else if (cookieBlockedByRemote) {
                message += '\n\nВнимание: адрес сервера не локальный – cookie YouTube отправляться не будут (нужны для приватных видео). Загрузка будет работать без них.';
            }
            showStatus(message, sendCookies && !cookieBlockedByRemote ? 'success' : 'warning');

            // Обновляем настройки во вкладках YouTube
            updateYouTubeTabs();
            // Чип соединения – сразу по новому адресу
            checkServer(serverUrl, false);
        });
    });

    // Проверка соединения: проверяем введённый URL, НЕ сохраняя его.
    // Сохранение происходит только по кнопке «Сохранить настройки».
    testBtn.addEventListener('click', function() {
        const serverUrl = serverUrlInput.value.trim();

        if (!serverUrl) {
            showStatus('Введите URL сервера', 'error');
            return;
        }

        testBtn.disabled = true;
        checkServer(serverUrl, true, function() {
            testBtn.disabled = false;
        });
    });

    // Функция для обновления вкладок YouTube
    function updateYouTubeTabs() {
        chrome.tabs.query({url: '*://*.youtube.com/*'}, function(tabs) {
            if (tabs.length > 0) {
                // Сообщаем контент-скриптам об обновлении настроек
                tabs.forEach(tab => {
                    chrome.tabs.sendMessage(tab.id, {
                        action: 'RELOAD_SETTINGS'
                    }, function(response) {
                        if (chrome.runtime.lastError) {
                            // Контент-скрипт может быть не загружен
                        }
                    });
                });
            }
        });
    }

    function showStatus(message, type) {
        statusDiv.textContent = message;
        statusDiv.className = `status ${type}`;
        statusDiv.style.display = 'block';
        statusDiv.style.whiteSpace = 'pre-line';

        // Не скрываем сообщения об ошибках автоматически
        if (type !== 'error' && type !== 'warning') {
            setTimeout(() => {
                statusDiv.style.display = 'none';
            }, 5000);
        }
    }

    checkYouTubeAuth();
    // Автопроверка соединения при открытии popup – «тихая»: только чип,
    // без большого блока статуса.
    checkServer(undefined, false);
});