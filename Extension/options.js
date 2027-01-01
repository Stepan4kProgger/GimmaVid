document.addEventListener('DOMContentLoaded', function() {
    // Загрузка сохраненных настроек из local-хранилища.
    // Для старых версий расширения (до 1.6) – разовый запасной источник
    // из sync-хранилища; миграцию выполняет background.
    chrome.storage.local.get(['serverUrl'], function(data) {
        if (data.serverUrl === undefined) {
            chrome.storage.sync.get(['serverUrl'], function(legacy) {
                document.getElementById('serverUrl').value =
                    legacy.serverUrl || 'http://localhost:8080';
            });
        } else {
            document.getElementById('serverUrl').value = data.serverUrl;
        }
    });

    // Индикатор соединения (тот же чип, что в popup): проверяем сохранённый
    // URL при открытии страницы; большой блок статуса здесь не нужен.
    const connChip = document.getElementById('connChip');
    const connText = document.getElementById('connText');
    function setChip(state, text) {
        connChip.classList.remove('ok', 'error');
        if (state !== 'checking') connChip.classList.add(state);
        connText.textContent = text;
    }
    // Версию yt-dlp не запрашиваем: на этой странице она не показывается.
    function checkChip(serverUrlOverride) {
        chrome.runtime.sendMessage({ action: 'CHECK_SERVER', serverUrl: serverUrlOverride }, function(response) {
            if (chrome.runtime.lastError) {
                setChip('error', 'Сервер недоступен');
            } else if (response.success) {
                setChip('ok', 'Сервер работает');
            } else {
                setChip('error', 'Сервер недоступен');
            }
        });
    }
    checkChip(undefined);

    // Тот же широковещательный сигнал, что и в popup.js (updateYouTubeTabs).
    // Дублирование намеренное: popup и options – разные контексты MV3
    // без общего модуля.
    function updateYouTubeTabs() {
        chrome.tabs.query({url: '*://*.youtube.com/*'}, function(tabs) {
            tabs.forEach(tab => {
                chrome.tabs.sendMessage(tab.id, {
                    action: 'RELOAD_SETTINGS'
                }, function() {
                    if (chrome.runtime.lastError) {
                        // Контент-скрипт может быть не загружен
                    }
                });
            });
        });
    }

    // Сохранение настроек
    document.getElementById('save').addEventListener('click', function() {
        const serverUrl = document.getElementById('serverUrl').value.trim();

        if (!serverUrl) {
            alert('Введите URL сервера');
            return;
        }

        // Та же проверка формата, что и в popup.js: иначе опечатка в адресе
        // сохранится и проявится только красным чипом.
        if (!serverUrl.startsWith('http://') && !serverUrl.startsWith('https://')) {
            alert('URL должен начинаться с http:// или https://');
            return;
        }

        chrome.storage.local.set({ serverUrl: serverUrl }, function() {
            alert('Настройки сохранены');
            // Открытые вкладки YouTube должны получить новый адрес, а чип –
            // перепроверить соединение сразу по нему.
            updateYouTubeTabs();
            checkChip(serverUrl);
        });
    });

    // Сброс настроек (local + остаточные данные sync)
    document.getElementById('reset').addEventListener('click', function() {
        if (confirm('Сбросить все настройки к значениям по умолчанию?')) {
            chrome.storage.local.clear(function() {
                chrome.storage.sync.clear(function() {
                    alert('Настройки сброшены');
                    location.reload();
                });
            });
        }
    });
});