// Дебаунс MutationObserver: на тяжёлой ленте YouTube мутации идут пачками,
// и полный querySelectorAll на каждую пачку заметен. Обрабатываем один раз
// после паузы в мутациях.
const OBSERVER_DEBOUNCE_MS = 250;

// Узлы, которые создаёт само расширение (кнопки, уведомления, стили).
// MutationObserver видит и собственные изменения: без этой проверки
// вставка каждой кнопки «Скачать» и каждое уведомление запускали бы
// полный повторный проход по документу.
const OWN_NODE_SELECTOR = '.yt-dlp-download-btn, .yt-dlp-notification, ' +
    '#yt-dlp-notification-queue, #yt-dlp-styles, #yt-dlp-spin-animation';

function isOwnMutation(mutation) {
    if (mutation.target.nodeType === 1 && mutation.target.closest(OWN_NODE_SELECTOR)) {
        return true;
    }
    for (const nodes of [mutation.addedNodes, mutation.removedNodes]) {
        for (const node of nodes) {
            if (node.nodeType === 1 && node.closest(OWN_NODE_SELECTOR)) {
                return true;
            }
        }
    }
    return false;
}

// Таблица знаний о DOM YouTube (D1): скан миниатюр, вставка кнопки и
// извлечение URL питаются отсюда – при смене вёрстки меняется только
// эта таблица, а не три несинхронных копии селекторов.
// match – селектор для querySelectorAll/matches;
// place – куда класть кнопку: 'self' – в сам контейнер, 'thumbnail' – в
// ближайшую обёртку ytd-thumbnail (если обёртки нет – в контейнер);
// innerLink – контейнер не ссылка, а div: URL видео берётся из ссылки
// внутри контейнера по этому селектору;
// metaCard/metaRow – кнопка ставится в строку сведений карточки (новая
// решётка): metaCard – родительский элемент карточки (closest), metaRow –
// селектор строки сведений внутри него (querySelector). Если строка не
// найдена – откат на раскладку из place (миниатюра).
const META_PLACE_NEW_GRID = {
    metaCard: 'yt-lockup-view-model',
    // Первая строка сведений: имя канала, просмотры, дата публикации.
    metaRow: 'yt-content-metadata-view-model .ytContentMetadataViewModelMetadataRow'
};

const THUMB_KINDS = [
    // Старый класс: якорь и есть миниатюра
    { match: 'a.yt-lockup-view-model__content-image[href*="/watch?v="]', place: 'self' },
    // Старый контейнер rich-grid-media: div, ссылка внутри
    { match: 'div#thumbnail.style-scope.ytd-rich-grid-media', place: 'self', innerLink: 'a[href*="/watch?v="]' },
    // Новый класс: якорь и есть миниатюра; кнопка – в строку сведений:
    // превью при наведении закрывает миниатюру и «съедает» кнопку там
    { match: 'a.ytLockupViewModelContentImage[href*="/watch?v="]', place: 'self', ...META_PLACE_NEW_GRID },
    // Ссылка внутри нового рендерера
    { match: 'ytd-rich-item-renderer a.ytLockupViewModelContentImage[href*="/watch?v="]', place: 'self', ...META_PLACE_NEW_GRID },
    // Карточки на страницах каналов, видео и плейлистов: миниатюра
    // внутри обёртки ytd-thumbnail
    { match: 'ytd-grid-video-renderer a#thumbnail.yt-simple-endpoint[href*="/watch?v="]', place: 'thumbnail' },
    { match: 'ytd-playlist-video-renderer a#thumbnail.yt-simple-endpoint[href*="/watch?v="]', place: 'thumbnail' },
    { match: 'ytd-video-renderer a#thumbnail.yt-simple-endpoint[href*="/watch?v="]', place: 'thumbnail' }
];

class YouTubeToYtDlpExtension {
    constructor() {
        this.sendCookies = true;
        this.processedThumbnails = new WeakSet();
        this.inFlightUrls = new Set();
        this.sentUrls = new Set();
        this.observer = null;
        this.observerTimer = null;
        this.notificationQueue = [];
        this.isShowingNotification = false;
        this.init();
    }

    async init() {
        await this.loadSettings();
        this.injectStyles();

        if (document.readyState === 'loading') {
            document.addEventListener('DOMContentLoaded', () => this.injectButtons());
        } else {
            this.injectButtons();
        }

        this.addMessageListener();

        // YouTube – SPA: при внутренней навигации страница не перезагружается,
        // поэтому перепроверяем миниатюры и страницу просмотра заново.
        document.addEventListener('yt-navigate-finish', () => {
            this.processThumbnails();
            this.processWatchPage();
        });
    }

    async loadSettings() {
        return new Promise((resolve) => {
            // serverUrl здесь не читается намеренно: контент-скрипт его не
            // использует – запросы на сервер отправляет фоновый service
            // worker (background.js), а адрес сервера остаётся в настройках.
            chrome.storage.local.get(['sendCookies'], (result) => {
                this.sendCookies = result.sendCookies !== false;
                resolve();
            });
        });
    }

    addMessageListener() {
        chrome.runtime.onMessage.addListener((request, sender, sendResponse) => {
            if (request.action === 'RELOAD_SETTINGS') {
                this.loadSettings().then(() => {
                    sendResponse({ success: true });
                });
                return true;
            }
        });
    }

    injectStyles() {
        if (document.getElementById('yt-dlp-styles')) return;

        const style = document.createElement('style');
        style.id = 'yt-dlp-styles';
        style.textContent = `
            .yt-dlp-download-btn {
                position: absolute !important;
                top: 8px !important;
                left: 8px !important;
                z-index: 1000 !important;
                background: linear-gradient(135deg, #FF5500, #FF8A30) !important;
                color: white !important;
                border: none !important;
                border-radius: 4px !important;
                padding: 6px 10px !important;
                cursor: pointer !important;
                font-size: 14px !important;
                font-weight: bold !important;
                opacity: 0.9 !important;
                transition: all 0.2s ease !important;
                box-shadow: 0 2px 8px rgba(0,0,0,0.3) !important;
                pointer-events: auto !important;
                font-family: Arial, sans-serif !important;
            }

            .yt-dlp-download-btn:hover {
                opacity: 1 !important;
                transform: scale(1.05) !important;
                box-shadow: 0 4px 12px rgba(0,0,0,0.4) !important;
            }

            /* Инлайн-кнопка в строке сведений (новая решётка): без
               абсолютного позиционирования, компактнее по размеру,
               прижимается к правому краю строки (margin-left: auto в
               flex-раскладке строки). */
            .yt-dlp-download-btn.yt-dlp-meta-btn {
                position: static !important;
                margin-left: auto !important;
                align-self: center !important;
                flex-shrink: 0 !important;
                padding: 3px 8px !important;
                font-size: 12px !important;
            }

            /* Кнопка на странице просмотра: не абсолютная, под заголовком */
            .yt-dlp-watch-btn {
                position: static !important;
                display: inline-block !important;
                margin: 8px 12px 4px 0 !important;
            }

            .yt-dlp-notification {
                color: white !important;
                padding: 12px 18px !important;
                border-radius: 6px !important;
                z-index: 100000 !important;
                font-size: 14px !important;
                font-weight: bold !important;
                box-shadow: 0 4px 12px rgba(0,0,0,0.3) !important;
                max-width: 300px !important;
                word-wrap: break-word !important;
                pointer-events: none !important;
                border: 2px solid !important;
                margin-bottom: 10px !important;
            }

            .yt-dlp-notification-queue {
                position: fixed !important;
                top: 20px !important;
                right: 20px !important;
                z-index: 100000 !important;
                display: flex !important;
                flex-direction: column-reverse !important;
                gap: 10px !important;
                pointer-events: none !important;
                max-height: 80vh !important;
                overflow: hidden !important;
            }

            .yt-dlp-progress-notification {
                background: #06222C !important;
                border-color: #01F8FD !important;
                color: #7DF0FC !important;
            }

            /* Относительное позиционирование для контейнеров миниатюр */
            a.yt-lockup-view-model__content-image,
            div#thumbnail.style-scope.ytd-rich-grid-media,
            a.ytLockupViewModelContentImage,
            ytd-thumbnail {
                position: relative !important;
            }
        `;
        document.head.appendChild(style);
    }

    injectButtons() {
        if (this.observer) {
            this.observer.disconnect();
        }
        if (this.observerTimer) {
            clearTimeout(this.observerTimer);
            this.observerTimer = null;
        }

        // Наблюдатель за всем document.body с subtree: сужение области
        // наблюдения рискованно (селекторы миниатюр менялись несколько раз),
        // поэтому вместо этого дебаунс – тяжёлый querySelectorAll выполняется
        // один раз на паузу в мутациях, а не на каждую пачку.
        this.observer = new MutationObserver((mutations) => {
            // Пакет, состоящий только из собственных изменений расширения,
            // перепроверку не требует – выходим без перепланирования.
            if (mutations.every(isOwnMutation)) {
                return;
            }
            if (this.observerTimer) {
                clearTimeout(this.observerTimer);
            }
            this.observerTimer = setTimeout(() => {
                this.observerTimer = null;
                this.processThumbnails();
                // На странице просмотра метаданные видео появляются отдельно
                // от миниатюр, поэтому проверяем её вместе с миниатюрами.
                if (location.pathname === '/watch') {
                    this.processWatchPage();
                }
            }, OBSERVER_DEBOUNCE_MS);
        });

        this.observer.observe(document.body, {
            childList: true,
            subtree: true
        });

        this.processThumbnails();
        this.processWatchPage();
    }

    processThumbnails() {
        // Комбинированный селектор всех известных типов миниатюр (D1:
        // список живёт в THUMB_KINDS и здесь не дублируется).
        const videoContainers = document.querySelectorAll(
            THUMB_KINDS.map(k => k.match).join(', ')
        );

        requestAnimationFrame(() => {
            for (const container of videoContainers) {
                if (this.processedThumbnails.has(container)) continue;

                this.processedThumbnails.add(container);
                this.addButtonToThumbnail(container);
            }
        });
    }

    processWatchPage() {
        // Кнопка на странице просмотра видео (/watch) – основной сценарий
        // пользователя: «смотрю видео, хочу скачать».
        const metadata = document.querySelector('ytd-watch-metadata') ||
                         document.querySelector('ytd-video-primary-info-renderer');
        if (!metadata || metadata.querySelector('.yt-dlp-download-btn')) {
            return;
        }

        const button = this.createDownloadButton();
        button.classList.add('yt-dlp-watch-btn');
        button.onclick = (e) => {
            e.preventDefault();
            e.stopPropagation();
            this.requestDownload(this.normalizeYouTubeUrl(location.href));
        };

        // Вставляем кнопку сразу под заголовком видео.
        const title = metadata.querySelector('h1');
        if (title && title.parentNode) {
            title.parentNode.insertBefore(button, title.nextSibling);
        } else {
            metadata.appendChild(button);
        }
    }

    addButtonToThumbnail(container) {
        const kind = THUMB_KINDS.find(k => container.matches(k.match));
        if (!kind) {
            return;
        }

        // Куда класть кнопку. Вариант строки сведений (D1: metaCard/
        // metaRow): кнопка ставится рядом со сведениями о видео – при
        // наведении превью закрывает миниатюру и «съедает» кнопку там.
        // Строка не найдена – старая раскладка (миниатюра): кнопка не
        // теряется при смене разметки YouTube.
        let placeTarget = null;
        let inline = false;
        if (kind.metaCard && kind.metaRow) {
            const card = container.closest(kind.metaCard);
            placeTarget = card ? card.querySelector(kind.metaRow) : null;
            inline = Boolean(placeTarget);
        }
        if (!placeTarget) {
            placeTarget = kind.place === 'thumbnail'
                ? (container.closest('ytd-thumbnail') || container)
                : container;
            placeTarget.style.position = 'relative';
        }

        // Проверка на дубль по месту вставки: в варианте строки кнопка
        // лежит НЕ внутри контейнера (миниатюры), поэтому проверка одного
        // контейнера её пропустила бы; проверка контейнера ловит кнопку,
        // оставленную на миниатюре предыдущей версией расширения.
        if (container.querySelector('.yt-dlp-download-btn') ||
            placeTarget.querySelector('.yt-dlp-download-btn')) {
            return;
        }

        const button = this.createDownloadButton();
        if (inline) {
            button.classList.add('yt-dlp-meta-btn');
        }
        placeTarget.appendChild(button);

        button.onclick = (e) => {
            e.stopPropagation();
            e.preventDefault();
            // Разбор URL целиком делает extractVideoUrl по той же таблице
            // THUMB_KINDS (D1): прежний предварительный поиск ссылки здесь
            // дублировал её первую половину и был избыточен.
            this.handleDownloadClick(container);
        };
    }

    createDownloadButton() {
        const button = document.createElement('button');
        button.textContent = 'Скачать';
        button.title = 'Скачать через приложение GimmaVid';
        button.className = 'yt-dlp-download-btn';
        // YouTube может пометить контейнер миниатюры aria-hidden="true".
        // Если кнопка получит фокус внутри такого контейнера, Chrome
        // заблокирует aria-hidden и напишет предупреждение в консоль.
        // preventDefault на mousedown снимает фокус с кнопки (клик при этом
        // происходит как обычно).
        button.addEventListener('mousedown', (e) => e.preventDefault());
        return button;
    }

    handleDownloadClick(thumbnail) {
        const videoUrl = this.extractVideoUrl(thumbnail);
        if (!videoUrl) {
            this.showNotification('Не удалось извлечь URL видео', true);
            return;
        }

        this.requestDownload(videoUrl);
    }

    requestDownload(videoUrl) {
        // Плейлисты не поддерживаются: приложение gimma-vid рассчитано на
        // одно видео, а чистая ссылка плейлиста приводит к ошибке анализа
        // на стороне yt-dlp. Отсеиваем такие ссылки до отправки.
        if (this.isPlaylistUrl(videoUrl)) {
            this.showNotification(
                'Плейлисты не поддерживаются.\n\nОткройте нужное видео и нажмите «Скачать».',
                true
            );
            return;
        }

        // Защита от двойного клика и повторной отправки: сервер не
        // дедуплицирует загрузки, два клика = две одинаковые загрузки.
        if (this.inFlightUrls.has(videoUrl)) {
            this.showNotification('Это видео уже отправляется, подождите', true);
            return;
        }
        if (this.sentUrls.has(videoUrl)) {
            // D11: URL блокируется на всю сессию вкладки (защита от двойных
            // кликов и от повторной постановки в очередь). Для пожилого
            // пользователя это тупик, если загрузка в приложении по какой-то
            // причине не началась, – поэтому текст направляет к «Повтор» в
            // истории приложения, а не просто констатирует факт отправки.
            this.showNotification(
                'Это видео уже было отправлено в приложение GimmaVid.\n\n' +
                'Если загрузка не началась – откройте приложение GimmaVid ' +
                'и нажмите «Повтор» в истории.',
                true
            );
            return;
        }
        this.inFlightUrls.add(videoUrl);

        try {
            let progressMessage = 'Отправка видео на скачивание...';
            progressMessage += this.sendCookies
                ? ' (с передачей cookie)'
                : ' (без передачи cookie)';
            const progressNotification = this.showProgressNotification(progressMessage);

            chrome.runtime.sendMessage({
                action: 'DOWNLOAD_VIDEO',
                videoUrl: videoUrl
            }, (response) => {
                if (progressNotification && progressNotification.parentNode) {
                    progressNotification.remove();
                }

                this.inFlightUrls.delete(videoUrl);

                if (chrome.runtime.lastError) {
                    console.error('Runtime error:', chrome.runtime.lastError);
                    this.showNotification('Ошибка расширения: ' + chrome.runtime.lastError.message, true);
                    return;
                }

                if (response && response.success) {
                    // Сервер отвечает сразу после постановки в очередь,
                    // а не после окончания загрузки – не обещаем «скачано».
                    // Успешно отправленные URL блокируем до конца сессии.
                    this.sentUrls.add(videoUrl);
                    this.showNotification('Отправлено в приложение GimmaVid', false);

                    // Предупреждение о cookie: ошибки авторизации приходят не
                    // в ответе сервера (он отвечает сразу), а позже в истории
                    // приложения, поэтому предупреждаем заранее – по фактам
                    // найденных cookie, а не по поиску подстрок в тексте.
                    if (this.sendCookies && response.cookiesFound === false) {
                        this.showNotification(
                            'Cookie YouTube не найдены.\n\n' +
                            'Приватные и возрастные видео могут не скачаться.',
                            true
                        );
                    } else if (this.sendCookies && response.hasAuth === false) {
                        this.showNotification(
                            'Среди cookie YouTube нет авторизационных.\n\n' +
                            'Приватные и возрастные видео могут не скачаться – ' +
                            'войдите в аккаунт YouTube в этом браузере.',
                            true
                        );
                    }
                    return;
                }

                const errorMsg = (response && response.error) || 'Неизвестная ошибка';
                // Ветвление по машинному коду из background.js; поиск по
                // подстрокам оставлен только как запасной вариант. Набор
                // кодов сверяется с background.js тестом
                // tools/tests/extension_contracts.test.js (D5).
                const code = response ? response.code : null;

                if (code === 'timeout') {
                    this.showNotification(
                        'Сервер не ответил за 20 секунд.\n\n' +
                        'Проверьте, что приложение GimmaVid запущено.',
                        true
                    );
                } else if (code === 'network') {
                    this.showNotification(
                        'Ошибка подключения к серверу:\n\n' +
                        '1. Сервер запущен?\n' +
                        '2. URL в настройках верный?\n' +
                        '3. Брандмауэр не блокирует?',
                        true
                    );
                } else if (code === 'http_403') {
                    this.showNotification(
                        'Сервер отклонил запрос.\n\n' +
                        'Запускайте скачивание кнопкой расширения GimmaVid.',
                        true
                    );
                } else if (code === 'http_404') {
                    this.showNotification(
                        'Сервер не найден.\n\n' +
                        'Проверьте URL сервера в настройках расширения.',
                        true
                    );
                } else if (code === 'http_5xx' || code === 'bad_response') {
                    this.showNotification('Ошибка на стороне сервера: ' + errorMsg, true);
                } else if (/cookie|кук|sign in|login|private/i.test(errorMsg)) {
                    this.showNotification(
                        'Для скачивания этого видео нужны cookie.\n\n' +
                        'Включите "Передавать cookie-файлы" в настройках\n' +
                        'и убедитесь, что вы авторизованы на YouTube.',
                        true
                    );
                } else {
                    this.showNotification('Ошибка загрузки: ' + errorMsg, true);
                }
            });
        } catch (error) {
            this.inFlightUrls.delete(videoUrl);
            console.error('Ошибка:', error);
            this.showNotification('Ошибка: ' + error.message, true);
        }
    }

    showProgressNotification(message) {
        let queueContainer = document.getElementById('yt-dlp-notification-queue');
        if (!queueContainer) {
            queueContainer = document.createElement('div');
            queueContainer.id = 'yt-dlp-notification-queue';
            queueContainer.className = 'yt-dlp-notification-queue';
            document.body.appendChild(queueContainer);
        }

        const notification = document.createElement('div');
        notification.className = 'yt-dlp-notification yt-dlp-progress-notification';

        const spinner = document.createElement('span');
        spinner.style.cssText = `
            display: inline-block;
            width: 14px;
            height: 14px;
            border: 2px solid #ffffff;
            border-radius: 50%;
            border-top-color: transparent;
            animation: yt-dlp-spin 1s linear infinite;
            margin-right: 8px;
            vertical-align: middle;
        `;
        notification.appendChild(spinner);
        notification.appendChild(document.createTextNode(message));

        if (!document.getElementById('yt-dlp-spin-animation')) {
            const spinStyle = document.createElement('style');
            spinStyle.id = 'yt-dlp-spin-animation';
            spinStyle.textContent = `
                @keyframes yt-dlp-spin {
                    0% { transform: rotate(0deg); }
                    100% { transform: rotate(360deg); }
                }
            `;
            document.head.appendChild(spinStyle);
        }

        queueContainer.insertBefore(notification, queueContainer.firstChild);

        notification.animate([
            { opacity: 0, transform: 'translateY(-100%)' },
            { opacity: 1, transform: 'translateY(0)' }
        ], { duration: 300, easing: 'ease-out' });

        return notification;
    }

    extractVideoUrl(element) {
        // Тип определяется той же таблицей THUMB_KINDS (D1): у якорей URL
        // берётся из href самого элемента, у div-контейнера – из ссылки
        // внутри по innerLink.
        const kind = THUMB_KINDS.find(k => element.matches(k.match));
        if (kind) {
            const link = kind.innerLink ? element.querySelector(kind.innerLink) : element;
            if (link && link.href) {
                return this.normalizeYouTubeUrl(link.href);
            }
        }
        // Прочие (старые страницы каналов, плейлистов и т.д.): любой
        // элемент с href.
        if (element.href) {
            return this.normalizeYouTubeUrl(element.href);
        }
        return null;
    }

    isPlaylistUrl(url) {
        // Чистый URL плейлиста: /playlist?list=... или ссылка с list= без v=.
        // Ссылки вида watch?v=X&list=PL нормализуются в чистый watch?v=X
        // (параметр list отбрасывается), поэтому их здесь нет.
        try {
            const urlObj = new URL(url, 'https://www.youtube.com');
            if (urlObj.pathname === '/playlist') {
                return true;
            }
            return urlObj.searchParams.has('list') && !urlObj.searchParams.has('v');
        } catch {
            return false;
        }
    }

    normalizeYouTubeUrl(url) {
        try {
            if (url.startsWith('/watch?v=')) {
                return `https://www.youtube.com${url}`;
            }

            const urlObj = new URL(url, 'https://www.youtube.com');

            const shortsMatch = urlObj.pathname.match(/^\/shorts\/([A-Za-z0-9_-]+)/);
            if (shortsMatch) {
                return `https://www.youtube.com/watch?v=${shortsMatch[1]}`;
            }

            if (urlObj.hostname === 'youtu.be') {
                const id = urlObj.pathname.slice(1).split('/')[0];
                if (id) return `https://www.youtube.com/watch?v=${id}`;
            }

            const videoId = urlObj.searchParams.get('v');
            return videoId ? `https://www.youtube.com/watch?v=${videoId}` : url;
        } catch {
            return url;
        }
    }

    showNotification(message, isError = false) {
        this.notificationQueue.push({ message, isError });

        if (!this.isShowingNotification) {
            this.processNotificationQueue();
        }
    }

    processNotificationQueue() {
        if (this.notificationQueue.length === 0) {
            this.isShowingNotification = false;
            return;
        }

        this.isShowingNotification = true;

        const { message, isError } = this.notificationQueue.shift();

        this.createNotificationElement(message, isError);

        setTimeout(() => {
            this.processNotificationQueue();
        }, 3000);
    }

    createNotificationElement(message, isError) {
        let queueContainer = document.getElementById('yt-dlp-notification-queue');
        if (!queueContainer) {
            queueContainer = document.createElement('div');
            queueContainer.id = 'yt-dlp-notification-queue';
            queueContainer.className = 'yt-dlp-notification-queue';
            document.body.appendChild(queueContainer);
        }

        const notification = document.createElement('div');
        notification.textContent = message;
        notification.className = 'yt-dlp-notification';

        notification.style.background = isError ? '#ff4444' : '#4CAF50';
        notification.style.borderColor = isError ? '#cc0000' : '#45a049';

        queueContainer.insertBefore(notification, queueContainer.firstChild);

        notification.animate([
            { opacity: 0, transform: 'translateY(-100%) translateX(0)' },
            { opacity: 1, transform: 'translateY(0) translateX(0)' }
        ], { duration: 300, easing: 'ease-out' });

        setTimeout(() => {
            notification.animate([
                { opacity: 1, transform: 'translateY(0) translateX(0)' },
                { opacity: 0, transform: 'translateY(0) translateX(100%)' }
            ], { duration: 300, easing: 'ease-in' }).onfinish = () => {
                notification.remove();
                if (queueContainer.children.length === 0) {
                    queueContainer.remove();
                }
            };
        }, 3000);
    }
}

if (!window.ytDlpExtension) {
    window.ytDlpExtension = new YouTubeToYtDlpExtension();
}
