// Дебаунс MutationObserver: на тяжёлой ленте YouTube мутации идут пачками,
// и полный querySelectorAll на каждую пачку заметен. Обрабатываем один раз
// после паузы в мутациях.
const OBSERVER_DEBOUNCE_MS = 250;

class YouTubeToYtDlpExtension {
    constructor() {
        this.serverUrl = 'http://localhost:8080';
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

        // YouTube — SPA: при внутренней навигации страница не перезагружается,
        // поэтому перепроверяем миниатюры и страницу просмотра заново.
        document.addEventListener('yt-navigate-finish', () => {
            this.processThumbnails();
            this.processWatchPage();
        });
    }

    async loadSettings() {
        return new Promise((resolve) => {
            chrome.storage.local.get(['serverUrl', 'sendCookies'], (result) => {
                this.serverUrl = result.serverUrl || this.serverUrl;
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
        // поэтому вместо этого дебаунс — тяжёлый querySelectorAll выполняется
        // один раз на паузу в мутациях, а не на каждую пачку.
        this.observer = new MutationObserver(() => {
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
        // Комбинированный селектор для всех типов миниатюр
        const videoContainers = document.querySelectorAll(`
            a.yt-lockup-view-model__content-image[href*="/watch?v="],
            div#thumbnail.style-scope.ytd-rich-grid-media,
            a.ytLockupViewModelContentImage[href*="/watch?v="],
            ytd-rich-item-renderer a.ytLockupViewModelContentImage[href*="/watch?v="],
            ytd-grid-video-renderer a#thumbnail.yt-simple-endpoint[href*="/watch?v="],
            ytd-playlist-video-renderer a#thumbnail.yt-simple-endpoint[href*="/watch?v="],
            ytd-video-renderer a#thumbnail.yt-simple-endpoint[href*="/watch?v="]
        `);

        requestAnimationFrame(() => {
            for (const container of videoContainers) {
                if (this.processedThumbnails.has(container)) continue;

                this.processedThumbnails.add(container);
                this.addButtonToThumbnail(container);
            }
        });
    }

    processWatchPage() {
        // Кнопка на странице просмотра видео (/watch) — основной сценарий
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
        // Проверяем, есть ли уже кнопка
        if (container.querySelector('.yt-dlp-download-btn')) {
            return;
        }

        const button = this.createDownloadButton();

        // Обработка разных типов контейнеров
        if (container.matches('a.yt-lockup-view-model__content-image')) {
            // Старый класс (может ещё встречаться)
            container.style.position = 'relative';
            container.appendChild(button);
        }
        else if (container.matches('div#thumbnail.style-scope.ytd-rich-grid-media')) {
            // Старый контейнер rich-grid-media
            container.style.position = 'relative';
            container.appendChild(button);
        }
        else if (container.matches('a.ytLockupViewModelContentImage')) {
            // Новый класс
            container.style.position = 'relative';
            container.appendChild(button);
        }
        else if (container.matches('ytd-rich-item-renderer a.ytLockupViewModelContentImage')) {
            // Ссылка внутри нового рендерера
            container.style.position = 'relative';
            container.appendChild(button);
        }
        else if (container.matches('ytd-grid-video-renderer a#thumbnail.yt-simple-endpoint')) {
            const thumbnailParent = container.closest('ytd-thumbnail');
            if (thumbnailParent) {
                thumbnailParent.style.position = 'relative';
                thumbnailParent.appendChild(button);
            } else {
                container.style.position = 'relative';
                container.appendChild(button);
            }
        }
        else if (container.matches('ytd-playlist-video-renderer a#thumbnail.yt-simple-endpoint')) {
            const thumbnailParent = container.closest('ytd-thumbnail');
            if (thumbnailParent) {
                thumbnailParent.style.position = 'relative';
                thumbnailParent.appendChild(button);
            } else {
                container.style.position = 'relative';
                container.appendChild(button);
            }
        }
        else if (container.matches('ytd-video-renderer a#thumbnail.yt-simple-endpoint')) {
            const thumbnailParent = container.closest('ytd-thumbnail');
            if (thumbnailParent) {
                thumbnailParent.style.position = 'relative';
                thumbnailParent.appendChild(button);
            } else {
                container.style.position = 'relative';
                container.appendChild(button);
            }
        }

        button.onclick = (e) => {
            e.stopPropagation();
            e.preventDefault();

            // Определяем элемент, содержащий URL видео
            let videoElement = container;

            // Для старых контейнеров rich-grid-media ищем ссылку внутри
            if (container.matches('div#thumbnail.style-scope.ytd-rich-grid-media')) {
                const videoLink = container.querySelector('a[href*="/watch?v="]');
                if (videoLink) {
                    videoElement = videoLink;
                }
            }
            // Для нового ytd-rich-item-renderer (если контейнер - это сам рендерер или вложенная ссылка)
            else if (container.closest('ytd-rich-item-renderer')) {
                const link = container.closest('ytd-rich-item-renderer').querySelector('a.ytLockupViewModelContentImage[href*="/watch?v="]');
                if (link) videoElement = link;
            }

            this.handleDownloadClick(videoElement);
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
            this.showNotification('Это видео уже было отправлено в приложение', true);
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
                    // а не после окончания загрузки — не обещаем «скачано».
                    // Успешно отправленные URL блокируем до конца сессии.
                    this.sentUrls.add(videoUrl);
                    this.showNotification('Отправлено в приложение GimmaVid', false);

                    // Предупреждение о cookie: ошибки авторизации приходят не
                    // в ответе сервера (он отвечает сразу), а позже в истории
                    // приложения, поэтому предупреждаем заранее — по фактам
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
                            'Приватные и возрастные видео могут не скачаться — ' +
                            'войдите в аккаунт YouTube в этом браузере.',
                            true
                        );
                    }
                    return;
                }

                const errorMsg = (response && response.error) || 'Неизвестная ошибка';
                // Ветвление по машинному коду из background.js; поиск по
                // подстрокам оставлен только как запасной вариант.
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
        // Старый класс
        if (element.matches('a.yt-lockup-view-model__content-image')) {
            return this.normalizeYouTubeUrl(element.href);
        }
        // Старый контейнер rich-grid-media
        if (element.matches('div#thumbnail.style-scope.ytd-rich-grid-media')) {
            const link = element.querySelector('a[href*="/watch?v="]');
            if (link) return this.normalizeYouTubeUrl(link.href);
        }
        // Новый класс
        if (element.matches('a.ytLockupViewModelContentImage')) {
            return this.normalizeYouTubeUrl(element.href);
        }
        // Новый рендерер
        if (element.closest('ytd-rich-item-renderer')) {
            const link = element.closest('ytd-rich-item-renderer').querySelector('a.ytLockupViewModelContentImage[href*="/watch?v="]');
            if (link) return this.normalizeYouTubeUrl(link.href);
        }
        // Прочие (старые страницы каналов, плейлистов и т.д.)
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

    destroy() {
        if (this.observer) {
            this.observer.disconnect();
            this.observer = null;
        }
        if (this.observerTimer) {
            clearTimeout(this.observerTimer);
            this.observerTimer = null;
        }

        this.notificationQueue = [];
        this.isShowingNotification = false;

        document.querySelectorAll('.yt-dlp-download-btn, .yt-dlp-notification, #yt-dlp-notification-queue').forEach(el => el.remove());
    }
}

if (!window.ytDlpExtension) {
    window.ytDlpExtension = new YouTubeToYtDlpExtension();
}
