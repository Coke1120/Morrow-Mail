#import <AppKit/AppKit.h>
#import <WebKit/WebKit.h>

#include <dlfcn.h>
#include <errno.h>
#include <math.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/stat.h>
#include <unistd.h>

static BOOL isCiEnvironment(void) {
    const char *ci = getenv("CI");
    if (!ci || !ci[0]) return NO;
    return strcmp(ci, "0") != 0 && strcasecmp(ci, "false") != 0;
}

static uint64_t smokeWatchdogSeconds(void) {
    return isCiEnvironment() ? 60 : 20;
}

static BOOL isSafeRegularSingleLinkFile(NSString *path) {
    if (!path.length || ![path hasPrefix:@"/"]) return NO;
    struct stat st;
    if (lstat(path.fileSystemRepresentation, &st) != 0) return NO;
    return !S_ISLNK(st.st_mode) && S_ISREG(st.st_mode) && st.st_nlink == 1;
}

static NSDictionary *invalidEnvelopeReply(NSString *message) {
    return @{
        @"success": @NO,
        @"error": @{
            @"code": @"invalid",
            @"message": message ?: @"Invalid request.",
            @"status": @0,
            @"retryable": @NO
        }
    };
}

static BOOL isSafeRegularDir(NSString *path) {
    if (!path.length) return NO;
    struct stat st;
    if (lstat(path.fileSystemRepresentation, &st) != 0) return NO;
    return !S_ISLNK(st.st_mode) && S_ISDIR(st.st_mode);
}

static BOOL isSafeSaveTargetPath(NSString *path) {
    if (!path.length || ![path hasPrefix:@"/"]) return NO;
    NSString *parent = path.stringByDeletingLastPathComponent;
    if (!isSafeRegularDir(parent)) return NO;
    struct stat st;
    if (lstat(path.fileSystemRepresentation, &st) == 0) {
        return !S_ISLNK(st.st_mode) && S_ISREG(st.st_mode) && st.st_nlink == 1;
    }
    return errno == ENOENT;
}

static NSString *sanitizePanelFilename(id rawName, NSString *fallback) {
    NSString *text = [rawName isKindOfClass:NSString.class] ? (NSString *)rawName : @"";
    NSString *base = text.lastPathComponent ?: @"";
    NSMutableString *clean = [NSMutableString new];
    for (NSUInteger i = 0; i < base.length; i++) {
        unichar ch = [base characterAtIndex:i];
        if (ch < 0x20 || ch == 0x7f || ch == '/' || ch == '\\' || ch == ':') {
            [clean appendString:@"_"];
        } else {
            [clean appendFormat:@"%C", ch];
        }
    }
    NSString *trimmed = [clean stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
    if (!trimmed.length || [trimmed isEqualToString:@"."] || [trimmed isEqualToString:@".."]) {
        return fallback;
    }
    if (trimmed.length > 240) {
        trimmed = [trimmed substringToIndex:240];
    }
    return trimmed;
}

static NSString *attachmentExtensionSuffix(NSString *original) {
    if (!original.length) return @"";
    NSString *lower = original.lowercaseString;
    for (NSString *tarSuffix in @[@".tar.gz", @".tar.bz2", @".tar.xz", @".tar.zst"]) {
        if (lower.length > tarSuffix.length && [lower hasSuffix:tarSuffix]) {
            return [original substringFromIndex:(original.length - tarSuffix.length)];
        }
    }
    NSRange dot = [original rangeOfString:@"." options:NSBackwardsSearch];
    if (dot.location == NSNotFound || dot.location == 0 || dot.location + 1 >= original.length) {
        return @"";
    }
    NSString *ext = [original substringFromIndex:dot.location];
    if (ext.length > 17) return @"";
    return ext;
}

static NSString *proposedDownloadFilename(NSDictionary *payload) {
    NSString *proposed = [payload[@"proposedFilename"] isKindOfClass:NSString.class] ? payload[@"proposedFilename"] : nil;
    if (proposed.length) {
        return sanitizePanelFilename(proposed, @"attachment");
    }
    NSString *stem = [payload[@"renameStem"] isKindOfClass:NSString.class] ? payload[@"renameStem"] : nil;
    NSString *orig = [payload[@"filename"] isKindOfClass:NSString.class] ? payload[@"filename"] : nil;
    if (stem.length && orig.length) {
        NSString *trimmedStem = [stem stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
        if (trimmedStem.length) {
            NSString *ext = attachmentExtensionSuffix(orig);
            NSString *combined = ext.length ? [trimmedStem stringByAppendingString:ext] : trimmedStem;
            return sanitizePanelFilename(combined, @"attachment");
        }
    }
    return sanitizePanelFilename(orig, @"attachment");
}

static BOOL isDangerousExternalExtension(NSString *path) {
    NSString *ext = path.pathExtension.lowercaseString;
    if (!ext.length) return NO;
    static NSSet<NSString *> *blocked = nil;
    if (!blocked) {
        blocked = [NSSet setWithArray:@[
            @"app", @"command", @"pkg", @"mpkg", @"terminal", @"tool",
            @"workflow", @"action", @"scpt", @"applescript", @"osascript",
            @"sh", @"zsh", @"bash", @"csh", @"pl", @"py", @"rb",
            @"dmg", @"inetloc", @"webloc", @"fileloc"
        ]];
    }
    return [blocked containsObject:ext];
}

static BOOL payloadHasCancelledFlag(NSDictionary *payload) {
    return [payload[@"cancelled"] isEqual:@YES] || [payload[@"canceled"] isEqual:@YES];
}

static NSString *attachmentPanelKey(BOOL isReader, id rawRequestId) {
    if (![rawRequestId isKindOfClass:NSString.class]) return nil;
    NSString *trimmed = [(NSString *)rawRequestId stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    if (!trimmed.length) return nil;
    return [NSString stringWithFormat:@"%@:%@", isReader ? @"reader" : @"main", trimmed];
}

static NSString *normalizedThemeValue(id raw) {
    NSString *str = nil;
    if ([raw isKindOfClass:NSString.class]) {
        str = (NSString *)raw;
    } else if ([raw isKindOfClass:NSDictionary.class]) {
        NSDictionary *dict = (NSDictionary *)raw;
        if ([dict[@"theme"] isKindOfClass:NSString.class]) {
            str = (NSString *)dict[@"theme"];
        } else if ([dict[@"data"] isKindOfClass:NSDictionary.class]
                   && [dict[@"data"][@"theme"] isKindOfClass:NSString.class]) {
            str = (NSString *)dict[@"data"][@"theme"];
        }
    }
    if (!str.length) return nil;
    NSString *lower = [[str stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet] lowercaseString];
    if ([lower isEqualToString:@"dark"] || [lower isEqualToString:@"light"] || [lower isEqualToString:@"system"]) {
        return lower;
    }
    return nil;
}

static NSString *hexStringForColor(NSColor *color) {
    NSColor *rgb = [color colorUsingColorSpace:NSColorSpace.sRGBColorSpace];
    if (!rgb) return @"";
    int r = (int)lround(rgb.redComponent * 255.0);
    int g = (int)lround(rgb.greenComponent * 255.0);
    int b = (int)lround(rgb.blueComponent * 255.0);
    return [NSString stringWithFormat:@"#%02x%02x%02x", r, g, b];
}

@protocol MorrowUNMutableContent <NSObject>
@property(nonatomic, copy) NSString *title;
@property(nonatomic, copy) NSString *body;
@property(nonatomic, copy) id sound;
@end

@protocol MorrowUNRequest <NSObject>
@property(nonatomic, readonly, copy) NSString *identifier;
+ (id<MorrowUNRequest>)requestWithIdentifier:(NSString *)identifier
                                     content:(id)content
                                     trigger:(id)trigger;
@end

@protocol MorrowUNNotification <NSObject>
@property(nonatomic, readonly, strong) id<MorrowUNRequest> request;
@end

@protocol MorrowUNNotificationResponse <NSObject>
@property(nonatomic, readonly, strong) id<MorrowUNNotification> notification;
@end

@protocol MorrowUNSound <NSObject>
+ (id)defaultSound;
@end

@protocol MorrowUNCenter <NSObject>
@property(nonatomic, weak) id delegate;
+ (id<MorrowUNCenter>)currentNotificationCenter;
- (void)requestAuthorizationWithOptions:(NSUInteger)options
                      completionHandler:(void (^)(BOOL granted, NSError *error))completionHandler;
- (void)addNotificationRequest:(id<MorrowUNRequest>)request
         withCompletionHandler:(void (^)(NSError *error))completionHandler;
@end

@protocol MorrowUNUserNotificationCenterDelegate <NSObject>
@optional
- (void)userNotificationCenter:(id)center
       willPresentNotification:(id<MorrowUNNotification>)notification
         withCompletionHandler:(void (^)(NSUInteger options))completionHandler;
- (void)userNotificationCenter:(id)center
    didReceiveNotificationResponse:(id<MorrowUNNotificationResponse>)response
             withCompletionHandler:(void (^)(void))completionHandler;
@end

@interface ComposeWindow : NSObject
@property(nonatomic, strong) NSWindow *window;
@property(nonatomic, strong) WKWebView *view;
@property(nonatomic) BOOL ready;
@property(nonatomic) BOOL closeRequested;
@end

@implementation ComposeWindow
@end

@interface PendingWebReply : NSObject
@property(nonatomic, copy) void (^replyHandler)(id, NSString *);
@property(nonatomic, weak) WKWebView *webView;
@property(nonatomic) BOOL reader;
@property(nonatomic) BOOL pdf;
@property(nonatomic, strong) NSNumber *composeID;
@property(nonatomic, strong) NSNumber *translateID;
@property(nonatomic, copy) NSString *channel;
@property(nonatomic, copy) NSString *revealToken;
@property(nonatomic, copy) NSString *themeCandidate;
@end

@implementation PendingWebReply
@end

@interface SyncRustWaiter : NSObject
@property(nonatomic, strong) NSCondition *cond;
@property(nonatomic) BOOL done;
@property(nonatomic, strong) NSDictionary *result;
- (void)completeWithResult:(NSDictionary *)result;
- (NSDictionary *)waitForResult;
@end

@implementation SyncRustWaiter
- (instancetype)init {
    self = [super init];
    if (self) {
        _cond = [NSCondition new];
    }
    return self;
}

- (void)completeWithResult:(NSDictionary *)result {
    [self.cond lock];
    self.result = result;
    self.done = YES;
    [self.cond broadcast];
    [self.cond unlock];
}

- (NSDictionary *)waitForResult {
    [self.cond lock];
    while (!self.done) {
        [self.cond wait];
    }
    NSDictionary *res = self.result;
    [self.cond unlock];
    return res;
}
@end

@interface MorrowInsetTitlebarWebView : WKWebView
@property(nonatomic, strong) NSEvent *lastLeftMouseDownEvent;
@property(nonatomic) NSTimeInterval lastLeftMouseDownUptime;
- (NSEvent *)takeRecentLeftMouseDownEventWithMaxAge:(NSTimeInterval)maxAge;
@end

@implementation MorrowInsetTitlebarWebView

- (void)mouseDown:(NSEvent *)event {
    if (event && event.type == NSEventTypeLeftMouseDown && event.window == self.window) {
        self.lastLeftMouseDownEvent = event;
        self.lastLeftMouseDownUptime = NSProcessInfo.processInfo.systemUptime;
    }
    [super mouseDown:event];
}

- (NSEvent *)takeRecentLeftMouseDownEventWithMaxAge:(NSTimeInterval)maxAge {
    NSEvent *event = self.lastLeftMouseDownEvent;
    NSTimeInterval recordedAt = self.lastLeftMouseDownUptime;
    self.lastLeftMouseDownEvent = nil;
    self.lastLeftMouseDownUptime = 0;
    if (!event || event.type != NSEventTypeLeftMouseDown || event.window != self.window) {
        return nil;
    }
    NSTimeInterval age = NSProcessInfo.processInfo.systemUptime - recordedAt;
    if (age < 0.0 || age > maxAge) {
        return nil;
    }
    return event;
}

@end

@interface MorrowWebView : NSObject <NSApplicationDelegate, NSWindowDelegate, NSMenuItemValidation,
                                      WKNavigationDelegate, WKUIDelegate, WKURLSchemeHandler,
                                      WKScriptMessageHandler, WKScriptMessageHandlerWithReply,
                                      MorrowUNUserNotificationCenterDelegate>
@property(nonatomic, strong) NSWindow *window;
@property(nonatomic, strong) WKWebView *webView;
@property(nonatomic, strong) NSWindow *readerWindow;
@property(nonatomic, strong) WKWebView *readerView;
@property(nonatomic) uint64_t nextReaderId;
@property(nonatomic) uint64_t readerId;
@property(nonatomic, strong) NSURL *readerEntry;
@property(nonatomic) NSUInteger smokeReadersClosed;
@property(nonatomic, strong) NSWindow *pdfWindow;
@property(nonatomic, strong) WKWebView *pdfView;
@property(nonatomic, strong) NSURL *pdfEntry;
@property(nonatomic, strong) NSData *pdfData;
@property(nonatomic) BOOL pdfNavigationStarted;
@property(nonatomic) BOOL pdfDelivered;
@property(nonatomic) BOOL pdfReady;
@property(nonatomic) BOOL pdfSaving;
@property(nonatomic) BOOL writerSmoke;
@property(nonatomic) BOOL liveSmoke;
@property(nonatomic) BOOL liveMode;
@property(nonatomic) BOOL firstPdfPageChecked;
@property(nonatomic, copy) NSString *liveReaderAccountId;
@property(nonatomic, copy) NSString *liveReaderMessageId;
@property(nonatomic, strong) NSMutableArray<NSString *> *pendingMessageLinks;
@property(nonatomic) BOOL mainLoaded;
@property(nonatomic) BOOL showingLinkNotice;
@property(nonatomic, copy) NSString *lastLinkNotice;
@property(nonatomic) NSUInteger linkNoticeCount;
@property(nonatomic) NSUInteger coldStartLinkCount;
@property(nonatomic) BOOL lastReaderKeepUnread;
@property(nonatomic) NSInteger initialPasteboardChangeCount;
@property(nonatomic, strong) WKWebView *receiptRenderView;
@property(nonatomic, strong) NSURL *composeEntry;
@property(nonatomic, strong) NSMutableDictionary<NSNumber *, ComposeWindow *> *composeWindows;
@property(nonatomic, strong) NSURL *translateEntry;
@property(nonatomic, strong) NSMutableDictionary<NSNumber *, NSWindow *> *translateWindows;
@property(nonatomic, strong) NSMutableDictionary<NSNumber *, NSString *> *translateSmoke;
@property(nonatomic) BOOL shellClosed;
@property(nonatomic) BOOL terminating;
@property(nonatomic) BOOL hideMainAfterFullScreenExit;
@property(nonatomic) BOOL mainInFullScreen;
@property(nonatomic) BOOL smokeTerminateOnFinish;
@property(nonatomic, strong) id<NSObject> smokeActivity;
@property(nonatomic) NSTimeInterval smokeStartedAt;
@property(nonatomic, copy) NSString *root;
@property(nonatomic, copy) NSString *preload;
@property(nonatomic, copy) NSString *smoke;
@property(nonatomic, strong) NSURL *entry;
@property(nonatomic, strong) NSURL *aiSetupEntry;
@property(nonatomic) int status;
@property(nonatomic, strong) dispatch_queue_t stdoutQueue;
@property(nonatomic) BOOL stdoutClosed;
@property(nonatomic, strong) NSLock *pendingLock;
@property(nonatomic) uint64_t nextRequestId;
@property(nonatomic, strong) NSMutableDictionary<NSNumber *, PendingWebReply *> *pendingAsync;
@property(nonatomic, strong) NSMutableDictionary<NSNumber *, SyncRustWaiter *> *syncWaiters;
@property(nonatomic) BOOL stdinClosed;
@property(nonatomic) void *unFramework;
@property(nonatomic) BOOL notificationsSupported;
@property(nonatomic, copy) NSString *dataStoreId;
@property(nonatomic, strong) WKWebsiteDataStore *sharedDataStore;
@property(nonatomic, strong) NSMutableArray<NSString *> *savedLocationOrder;
@property(nonatomic, strong) NSMutableDictionary<NSString *, NSString *> *savedLocationPaths;
@property(nonatomic, strong) NSMutableArray<NSString *> *emlLocationOrder;
@property(nonatomic, strong) NSMutableDictionary<NSString *, NSString *> *emlLocationPaths;
@property(nonatomic, copy) NSString *pendingQuitNonce;
@property(nonatomic) BOOL pendingQuitShown;
@property(nonatomic, strong) NSMutableArray<NSNumber *> *smokeConfirmQueue;
@property(nonatomic, copy) NSString *smokeLastConfirmMessage;
@property(nonatomic, strong) NSMutableArray *smokeOpenPanelQueue;
@property(nonatomic, strong) NSMutableArray *smokeNativePanelQueue;
@property(nonatomic, strong) NSMutableDictionary<NSString *, NSMutableDictionary *> *activeSavePanels;
@property(nonatomic) NSUInteger smokeSecondaryClosedCount;
@property(nonatomic) NSUInteger smokeOpenPanelCount;
@property(nonatomic) NSUInteger smokePrintCount;
@property(nonatomic) NSUInteger smokeTitlebarDragCount;
@property(nonatomic) NSUInteger smokeTitlebarZoomCount;
@property(nonatomic, copy) NSString *smokeLastTitlebarAction;
@property(nonatomic) NSInteger smokeEventNumber;
@property(nonatomic) BOOL smokeReaderClosedViaScript;
@property(nonatomic) BOOL receiptPreparing;
@property(nonatomic, strong) NSDictionary *smokeLastShellAction;
@property(nonatomic) BOOL smokeFailNextShellAction;
@property(nonatomic, copy) NSString *smokeScratchDir;
@property(nonatomic, copy) NSString *currentTheme;
@property(nonatomic, strong) NSMutableDictionary<NSValue *, NSMutableDictionary *> *webViewRecoveryState;
- (void)startStdinReaderThread;
- (void)fail:(NSString *)message;
- (NSDictionary *)rustReply:(NSDictionary *)request;
@end

@implementation MorrowWebView

- (instancetype)init {
    self = [super init];
    if (self) {
        _stdoutQueue = dispatch_queue_create("com.morrowmail.desktop.stdout", DISPATCH_QUEUE_SERIAL);
        _pendingLock = [NSLock new];
        _pendingAsync = [NSMutableDictionary new];
        _syncWaiters = [NSMutableDictionary new];
        _savedLocationOrder = [NSMutableArray new];
        _savedLocationPaths = [NSMutableDictionary new];
        _emlLocationOrder = [NSMutableArray new];
        _emlLocationPaths = [NSMutableDictionary new];
        _smokeConfirmQueue = [NSMutableArray new];
        _smokeOpenPanelQueue = [NSMutableArray new];
        _smokeNativePanelQueue = [NSMutableArray new];
        _activeSavePanels = [NSMutableDictionary new];
        _webViewRecoveryState = [NSMutableDictionary new];
    }
    return self;
}

- (WKWebView *)makeWebView:(NSRect)frame persistent:(BOOL)allowPersistent insetTitlebar:(BOOL)insetTitlebar {
    WKWebViewConfiguration *config = [WKWebViewConfiguration new];
    config.websiteDataStore = (allowPersistent && self.sharedDataStore)
        ? self.sharedDataStore
        : [WKWebsiteDataStore nonPersistentDataStore];
    [config setURLSchemeHandler:self forURLScheme:@"morrow"];
    [config.userContentController addScriptMessageHandlerWithReply:self
        contentWorld:WKContentWorld.pageWorld name:@"morrow"];
    WKUserScript *script = [[WKUserScript alloc] initWithSource:self.preload
        injectionTime:WKUserScriptInjectionTimeAtDocumentStart forMainFrameOnly:YES];
    [config.userContentController addUserScript:script];
    if (insetTitlebar) {
        [config.userContentController addScriptMessageHandler:self
            contentWorld:WKContentWorld.defaultClientWorld name:@"morrowTitlebar"];
        NSString *titlebarScriptSource =
            @"(() => {\n"
            "  const NO_DRAG = 'button, input, select, textarea, a, label, summary, [role=\"button\"], [tabindex], [contenteditable], dialog';\n"
            "  const DRAG_ZONE = '.rail-brand, .workspace > header, .list-head, .space-head';\n"
            "  const postTitlebar = (action) => {\n"
            "    try {\n"
            "      const handler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.morrowTitlebar;\n"
            "      if (handler) handler.postMessage({ action });\n"
            "    } catch (_) {}\n"
            "  };\n"
            "  const syncRailWidth = () => {\n"
            "    const root = document.documentElement;\n"
            "    if (!root) return;\n"
            "    const inset = root.dataset.macosTitlebar === 'inset';\n"
            "    const fullscreen = root.dataset.macosFullscreen === '1';\n"
            "    const expanded = root.dataset.nav === 'expanded';\n"
            "    if (inset && !fullscreen && !expanded) {\n"
            "      if (root.style.getPropertyValue('--rail-w') !== '78px') {\n"
            "        root.style.setProperty('--rail-w', '78px');\n"
            "      }\n"
            "    } else if (root.style.getPropertyValue('--rail-w')) {\n"
            "      root.style.removeProperty('--rail-w');\n"
            "    }\n"
            "  };\n"
            "  const isDraggableEvent = (event) => {\n"
            "    const root = document.documentElement;\n"
            "    if (!root || root.dataset.macosTitlebar !== 'inset' || root.dataset.macosFullscreen === '1') return false;\n"
            "    if (!event.isTrusted || event.defaultPrevented || event.button !== 0) return false;\n"
            "    if (event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return false;\n"
            "    const rawTarget = event.target;\n"
            "    const target = rawTarget instanceof Element ? rawTarget : (rawTarget && rawTarget.parentElement);\n"
            "    if (!target) return false;\n"
            "    if (target.closest(NO_DRAG)) return false;\n"
            "    return event.clientY < 38 || Boolean(target.closest(DRAG_ZONE));\n"
            "  };\n"
            "  let observedRoot = null;\n"
            "  const attachRoot = () => {\n"
            "    const root = document.documentElement;\n"
            "    if (!root) return;\n"
            "    root.dataset.macosTitlebar = 'inset';\n"
            "    syncRailWidth();\n"
            "    if (observedRoot !== root) {\n"
            "      observedRoot = root;\n"
            "      document.removeEventListener('readystatechange', attachRoot);\n"
            "      const observer = new MutationObserver(syncRailWidth);\n"
            "      observer.observe(root, {\n"
            "        attributes: true,\n"
            "        attributeFilter: ['data-nav', 'data-macos-fullscreen', 'data-macos-titlebar'],\n"
            "      });\n"
            "    }\n"
            "  };\n"
            "  if (document.documentElement) {\n"
            "    attachRoot();\n"
            "  } else {\n"
            "    document.addEventListener('readystatechange', attachRoot);\n"
            "    document.addEventListener('DOMContentLoaded', attachRoot, { once: true });\n"
            "  }\n"
            "  document.addEventListener('mousedown', (event) => {\n"
            "    if (event.detail !== 1) return;\n"
            "    if (!isDraggableEvent(event)) return;\n"
            "    postTitlebar('drag');\n"
            "  }, false);\n"
            "  document.addEventListener('dblclick', (event) => {\n"
            "    if (!isDraggableEvent(event)) return;\n"
            "    postTitlebar('zoom');\n"
            "  }, false);\n"
            "})();";
        WKUserScript *titlebarScript = [[WKUserScript alloc] initWithSource:titlebarScriptSource
            injectionTime:WKUserScriptInjectionTimeAtDocumentStart
            forMainFrameOnly:YES
            inContentWorld:WKContentWorld.defaultClientWorld];
        [config.userContentController addUserScript:titlebarScript];
    }

    WKWebView *view = insetTitlebar
        ? [[MorrowInsetTitlebarWebView alloc] initWithFrame:frame configuration:config]
        : [[WKWebView alloc] initWithFrame:frame configuration:config];
    view.navigationDelegate = self;
    view.UIDelegate = self;
    return view;
}

- (WKWebView *)makeWebView:(NSRect)frame persistent:(BOOL)allowPersistent {
    return [self makeWebView:frame persistent:allowPersistent insetTitlebar:NO];
}

- (WKWebView *)makeWebView:(NSRect)frame {
    return [self makeWebView:frame persistent:YES insetTitlebar:NO];
}

- (NSColor *)backgroundColorForTheme:(NSString *)theme {
    NSColor *darkColor = [NSColor colorWithSRGBRed:(20.0 / 255.0) green:(20.0 / 255.0) blue:(20.0 / 255.0) alpha:1.0];
    NSColor *lightColor = [NSColor colorWithSRGBRed:(246.0 / 255.0) green:(247.0 / 255.0) blue:(245.0 / 255.0) alpha:1.0];
    if ([theme isEqualToString:@"dark"]) return darkColor;
    if ([theme isEqualToString:@"light"]) return lightColor;
    NSAppearanceName best = [NSApp.effectiveAppearance bestMatchFromAppearancesWithNames:@[
        NSAppearanceNameDarkAqua, NSAppearanceNameAqua
    ]];
    return [best isEqualToString:NSAppearanceNameDarkAqua] ? darkColor : lightColor;
}

- (void)applyTheme:(NSString *)theme toWindow:(NSWindow *)window {
    if (!window) return;
    if ([theme isEqualToString:@"dark"]) {
        window.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
    } else if ([theme isEqualToString:@"light"]) {
        window.appearance = [NSAppearance appearanceNamed:NSAppearanceNameAqua];
    } else {
        window.appearance = nil;
    }
    NSColor *bg = [self backgroundColorForTheme:theme];
    window.backgroundColor = bg;
    if ([window.contentView isKindOfClass:WKWebView.class]) {
        if (@available(macOS 12.0, *)) {
            ((WKWebView *)window.contentView).underPageBackgroundColor = bg;
        }
    }
}

- (void)applyThemeToAllWindows:(NSString *)theme {
    self.currentTheme = theme;
    [self applyTheme:theme toWindow:self.window];
    [self applyTheme:theme toWindow:self.readerWindow];
    [self applyTheme:theme toWindow:self.pdfWindow];
    for (ComposeWindow *compose in self.composeWindows.allValues) {
        [self applyTheme:theme toWindow:compose.window];
    }
    for (NSWindow *win in self.translateWindows.allValues) {
        [self applyTheme:theme toWindow:win];
    }
}

- (void)syncThemeFromChannel:(NSString *)channel replyValue:(id)replyValue fallbackCandidate:(NSString *)candidate {
    if (!channel.length) return;
    BOOL isThemeChannel = [channel isEqualToString:@"config:getTheme"]
        || [channel isEqualToString:@"config:setTheme"]
        || [channel isEqualToString:@"settings:get"]
        || [channel isEqualToString:@"settings:save"];
    if (!isThemeChannel) return;
    NSString *theme = normalizedThemeValue(replyValue);
    if (!theme && candidate.length) {
        BOOL failedEnvelope = [replyValue isKindOfClass:NSDictionary.class]
            && ([replyValue[@"success"] isEqual:@NO] || [replyValue[@"ok"] isEqual:@NO]);
        if (!failedEnvelope) {
            theme = candidate;
        }
    }
    if (theme) {
        [self applyThemeToAllWindows:theme];
    }
}

- (NSWindow *)makeWindow:(NSRect)frame view:(WKWebView *)view kind:(NSString *)kind {
    BOOL isMainKind = [kind isEqualToString:@"main"];
    NSMutableArray *displays = [NSMutableArray new];
    for (NSScreen *screen in NSScreen.screens) {
        NSRect area = screen.visibleFrame;
        [displays addObject:@{@"workArea": @{
            @"x": @(area.origin.x), @"y": @(area.origin.y),
            @"width": @(area.size.width), @"height": @(area.size.height)
        }}];
    }
    NSDictionary *placement = [self rustReply:@{@"source": @"placeWindow", @"request": @{
        @"kind": kind ?: @"other", @"width": @(frame.size.width), @"height": @(frame.size.height), @"displays": displays
    }}][@"value"][@"bounds"];
    BOOL hasOrigin = NO;
    if (placement) {
        frame.size = NSMakeSize([placement[@"width"] doubleValue], [placement[@"height"] doubleValue]);
        if ([placement[@"x"] isKindOfClass:NSNumber.class] && [placement[@"y"] isKindOfClass:NSNumber.class]) {
            frame.origin = NSMakePoint([placement[@"x"] doubleValue], [placement[@"y"] doubleValue]);
            hasOrigin = YES;
        }
    }
    NSWindowStyleMask styleMask = NSWindowStyleMaskTitled
        | NSWindowStyleMaskClosable
        | NSWindowStyleMaskMiniaturizable
        | NSWindowStyleMaskResizable;
    if (isMainKind) {
        styleMask |= NSWindowStyleMaskFullSizeContentView;
    }
    NSWindow *window = [[NSWindow alloc] initWithContentRect:frame
        styleMask:styleMask
        backing:NSBackingStoreBuffered defer:NO];
    if (isMainKind) {
        window.titlebarAppearsTransparent = YES;
        window.titleVisibility = NSWindowTitleHidden;
    }
    window.releasedWhenClosed = NO;
    window.delegate = self;
    window.contentView = view;
    window.initialFirstResponder = view;
    NSScreen *targetScreen = window.screen ?: self.window.screen ?: NSScreen.mainScreen ?: NSScreen.screens.firstObject;
    CGFloat minW = isMainKind ? 760.0 : 520.0;
    CGFloat minH = isMainKind ? 520.0 : 420.0;
    if (targetScreen) {
        NSRect maxContent = [window contentRectForFrameRect:targetScreen.visibleFrame];
        if (maxContent.size.width > 0.0) minW = MIN(minW, maxContent.size.width);
        if (maxContent.size.height > 0.0) minH = MIN(minH, maxContent.size.height);
    }
    window.contentMinSize = NSMakeSize(minW, minH);
    if (isMainKind) {
        if (hasOrigin) {
            [window setFrame:frame display:NO];
        } else {
            [window setContentSize:frame.size];
        }
    }
    [self applyTheme:self.currentTheme toWindow:window];
    if (!hasOrigin) [window center];
    return window;
}

- (NSWindow *)makeWindow:(NSRect)frame view:(WKWebView *)view {
    return [self makeWindow:frame view:view kind:@"other"];
}

- (void)saveWindowState:(NSWindow *)window kind:(NSString *)kind {
    if (!window || !kind.length) return;
    NSRect frame = window.frame;
    NSRect content = (window.styleMask & NSWindowStyleMaskFullSizeContentView)
        ? frame
        : [window contentRectForFrameRect:frame];
    [self rustReply:@{@"source": @"saveWindowState", @"request": @{
        @"kind": kind,
        @"patch": @{
            @"x": @(frame.origin.x), @"y": @(frame.origin.y),
            @"width": @(content.size.width), @"height": @(content.size.height)
        }
    }}];
}

- (void)setupMainMenu {
    NSMenu *menuBar = [NSMenu new];

    NSMenuItem *appItem = [[NSMenuItem alloc] initWithTitle:@"Morrow Mail" action:nil keyEquivalent:@""];
    NSMenu *appMenu = [[NSMenu alloc] initWithTitle:@"Morrow Mail"];
    NSMenuItem *aboutItem = [appMenu addItemWithTitle:@"About Morrow Mail"
                                               action:@selector(openAboutMenu:)
                                        keyEquivalent:@""];
    aboutItem.target = self;
    [appMenu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *settingsItem = [appMenu addItemWithTitle:@"Settings…"
                                                  action:@selector(openSettingsMenu:)
                                           keyEquivalent:@","];
    settingsItem.target = self;
    [appMenu addItem:[NSMenuItem separatorItem]];
    [appMenu addItemWithTitle:@"Hide Morrow Mail"
                       action:@selector(hide:)
                keyEquivalent:@"h"];
    NSMenuItem *hideOthersItem = [appMenu addItemWithTitle:@"Hide Others"
                                                    action:@selector(hideOtherApplications:)
                                             keyEquivalent:@"h"];
    hideOthersItem.keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagOption;
    [appMenu addItemWithTitle:@"Show All"
                       action:@selector(unhideAllApplications:)
                keyEquivalent:@""];
    [appMenu addItem:[NSMenuItem separatorItem]];
    [appMenu addItemWithTitle:@"Quit Morrow Mail"
                       action:@selector(terminate:)
                keyEquivalent:@"q"];
    appItem.submenu = appMenu;
    [menuBar addItem:appItem];

    NSMenuItem *fileItem = [[NSMenuItem alloc] initWithTitle:@"File" action:nil keyEquivalent:@""];
    NSMenu *fileMenu = [[NSMenu alloc] initWithTitle:@"File"];
    NSMenuItem *newMailItem = [fileMenu addItemWithTitle:@"New Mail"
                                                  action:@selector(newMailMenu:)
                                           keyEquivalent:@"n"];
    newMailItem.target = self;
    [fileMenu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *preview = [fileMenu addItemWithTitle:@"Preview Reader as PDF…"
                                              action:@selector(previewReaderPdf:)
                                       keyEquivalent:@""];
    preview.target = self;
    NSMenuItem *printItem = [fileMenu addItemWithTitle:@"Print…"
                                                action:@selector(printActiveView:)
                                         keyEquivalent:@"p"];
    printItem.target = self;
    [fileMenu addItem:[NSMenuItem separatorItem]];
    [fileMenu addItemWithTitle:@"Close Window"
                        action:@selector(performClose:)
                 keyEquivalent:@"w"];
    fileItem.submenu = fileMenu;
    [menuBar addItem:fileItem];

    NSMenuItem *editItem = [[NSMenuItem alloc] initWithTitle:@"Edit" action:nil keyEquivalent:@""];
    NSMenu *editMenu = [[NSMenu alloc] initWithTitle:@"Edit"];
    [editMenu addItemWithTitle:@"Undo"
                        action:@selector(undo:)
                 keyEquivalent:@"z"];
    NSMenuItem *redoItem = [editMenu addItemWithTitle:@"Redo"
                                               action:@selector(redo:)
                                        keyEquivalent:@"Z"];
    redoItem.keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagShift;
    [editMenu addItem:[NSMenuItem separatorItem]];
    [editMenu addItemWithTitle:@"Cut"
                        action:@selector(cut:)
                 keyEquivalent:@"x"];
    [editMenu addItemWithTitle:@"Copy"
                        action:@selector(copy:)
                 keyEquivalent:@"c"];
    [editMenu addItemWithTitle:@"Paste"
                        action:@selector(paste:)
                 keyEquivalent:@"v"];
    NSMenuItem *pastePlainItem = [editMenu addItemWithTitle:@"Paste and Match Style"
                                                     action:@selector(pasteAsPlainText:)
                                              keyEquivalent:@"V"];
    pastePlainItem.keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagOption | NSEventModifierFlagShift;
    [editMenu addItemWithTitle:@"Delete"
                        action:@selector(delete:)
                 keyEquivalent:@""];
    [editMenu addItemWithTitle:@"Select All"
                        action:@selector(selectAll:)
                 keyEquivalent:@"a"];
    [editMenu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *findItem = [editMenu addItemWithTitle:@"Find…"
                                               action:@selector(findMenu:)
                                        keyEquivalent:@"f"];
    findItem.target = self;
    editItem.submenu = editMenu;
    [menuBar addItem:editItem];

    NSMenuItem *viewItem = [[NSMenuItem alloc] initWithTitle:@"View" action:nil keyEquivalent:@""];
    NSMenu *viewMenu = [[NSMenu alloc] initWithTitle:@"View"];
    NSMenuItem *reloadItem = [viewMenu addItemWithTitle:@"Reload"
                                                 action:@selector(reloadActiveView:)
                                          keyEquivalent:@"R"];
    reloadItem.keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagShift;
    reloadItem.target = self;
    [viewMenu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *actualSizeItem = [viewMenu addItemWithTitle:@"Actual Size"
                                                     action:@selector(resetPageZoom:)
                                              keyEquivalent:@"0"];
    actualSizeItem.target = self;
    NSMenuItem *zoomInItem = [viewMenu addItemWithTitle:@"Zoom In"
                                                 action:@selector(zoomPageIn:)
                                          keyEquivalent:@"="];
    zoomInItem.target = self;
    NSMenuItem *zoomOutItem = [viewMenu addItemWithTitle:@"Zoom Out"
                                                  action:@selector(zoomPageOut:)
                                           keyEquivalent:@"-"];
    zoomOutItem.target = self;
    viewItem.submenu = viewMenu;
    [menuBar addItem:viewItem];

    NSMenuItem *windowItem = [[NSMenuItem alloc] initWithTitle:@"Window" action:nil keyEquivalent:@""];
    NSMenu *windowMenu = [[NSMenu alloc] initWithTitle:@"Window"];
    [windowMenu addItemWithTitle:@"Minimize"
                          action:@selector(performMiniaturize:)
                   keyEquivalent:@"m"];
    [windowMenu addItemWithTitle:@"Zoom"
                          action:@selector(performZoom:)
                   keyEquivalent:@""];
    [windowMenu addItem:[NSMenuItem separatorItem]];
    [windowMenu addItemWithTitle:@"Bring All to Front"
                          action:@selector(arrangeInFront:)
                   keyEquivalent:@""];
    windowItem.submenu = windowMenu;
    [menuBar addItem:windowItem];

    NSApp.mainMenu = menuBar;
    NSApp.windowsMenu = windowMenu;
}

- (void)applicationDidFinishLaunching:(__unused NSNotification *)notification {
    if (self.stdinClosed) {
        self.status = 1;
        [self stop];
        return;
    }
    if (self.liveMode && !self.smoke.length && self.dataStoreId.length) {
        NSUUID *uuid = [[NSUUID alloc] initWithUUIDString:self.dataStoreId];
        if (uuid) {
            if (@available(macOS 14.0, *)) {
                self.sharedDataStore = [WKWebsiteDataStore dataStoreForIdentifier:uuid];
            } else {
                self.sharedDataStore = [WKWebsiteDataStore defaultDataStore];
            }
        }
    }
    self.entry = [NSURL URLWithString:@"morrow://local/renderer/index.html"];
    self.readerEntry = [NSURL URLWithString:[self.entry.absoluteString stringByAppendingString:@"?role=reader"]];
    self.composeEntry = [NSURL URLWithString:[self.entry.absoluteString stringByAppendingString:@"?role=compose"]];
    self.composeWindows = [NSMutableDictionary new];
    self.translateEntry = [NSURL URLWithString:[self.entry.absoluteString stringByAppendingString:@"?role=translate"]];
    self.translateWindows = [NSMutableDictionary new];
    self.translateSmoke = [NSMutableDictionary new];
    self.pdfEntry = [NSURL URLWithString:@"morrow://local/renderer/receipt-pdf-preview.html"];
    self.aiSetupEntry = [NSURL URLWithString:@"morrow://local/renderer/ai-setup.html"];
    [self setupUserNotifications];
    [self setupMainMenu];
    NSDictionary *initialThemeReply = [self rustReply:@{
        @"source": @"main",
        @"request": @{@"operation": @"invoke", @"channel": @"config:getTheme"}
    }];
    NSString *initialTheme = normalizedThemeValue(initialThemeReply[@"value"]);
    if (initialTheme) {
        self.currentTheme = initialTheme;
    }
    NSScreen *initialScreen = NSScreen.mainScreen ?: NSScreen.screens.firstObject;
    NSRect initialVisible = initialScreen ? initialScreen.visibleFrame : NSMakeRect(0, 0, 1240, 792);
    CGFloat initW = initialVisible.size.width > 0 ? MIN(1240.0, initialVisible.size.width) : 1240.0;
    CGFloat initH = initialVisible.size.height > 0 ? MIN(792.0, initialVisible.size.height) : 792.0;
    NSRect frame = NSMakeRect(0, 0, initW, initH);
    self.webView = [self makeWebView:frame persistent:YES insetTitlebar:YES];
    self.window = [self makeWindow:frame view:self.webView kind:@"main"];
    self.window.title = (self.liveMode || self.liveSmoke) ? @"Morrow Mail" : @"Morrow Mail — native fixture";
    if (self.smoke.length && !self.smokeActivity) {
        self.smokeActivity = [NSProcessInfo.processInfo
            beginActivityWithOptions:NSActivityUserInitiated | NSActivityLatencyCritical
            reason:@"Morrow WKWebView smoke"];
    }
    [self.window makeKeyAndOrderFront:nil];
    if (self.smoke.length) [self.window orderFrontRegardless];
    [self.webView loadRequest:[NSURLRequest requestWithURL:self.entry]];
    if (self.smoke.length) {
        self.smokeStartedAt = NSProcessInfo.processInfo.systemUptime;
        uint64_t timeoutSeconds = smokeWatchdogSeconds();
        __weak MorrowWebView *weakSelf = self;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(timeoutSeconds * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
            if (weakSelf.webView || weakSelf.pdfWindow || weakSelf.composeWindows.count || weakSelf.translateWindows.count) {
                NSTimeInterval elapsed = NSProcessInfo.processInfo.systemUptime - weakSelf.smokeStartedAt;
                [weakSelf fail:[NSString stringWithFormat:@"WKWebView smoke timed out after %llus (elapsed=%.2fs)",
                    timeoutSeconds, elapsed]];
            }
        });
    }
}

- (void)teardownReaderWindow:(NSWindow *)window view:(WKWebView *)view notifyRust:(BOOL)notifyRust {
    uint64_t closedId = self.readerId;
    self.readerId = 0;
    self.receiptPreparing = NO;
    if (window) [self saveWindowState:window kind:@"reader"];
    [self clearReceiptRenderView];
    [self.pdfWindow close];
    if (window) {
        if (window.attachedSheet) [window endSheet:window.attachedSheet returnCode:NSModalResponseCancel];
        [window unbind:NSTitleBinding];
    }
    if (view && window) {
        [self releaseView:view fromWindow:window];
    }
    self.readerView = nil;
    self.readerWindow = nil;
    if (notifyRust) {
        self.liveReaderAccountId = nil;
        self.liveReaderMessageId = nil;
        if (closedId > 0) {
            [self rustReply:@{@"source": @"readerClosedId", @"request": @(closedId)}];
        } else {
            [self rustReply:@{@"source": @"readerClosed"}];
        }
        if (!self.shellClosed && self.window.isVisible) [self.window makeKeyWindow];
    }
}

- (void)openReader {
    self.smokeReaderClosedViaScript = NO;
    if (self.readerWindow || self.readerView) {
        NSWindow *oldWindow = self.readerWindow;
        WKWebView *oldView = self.readerView;
        uint64_t oldId = self.readerId;
        [self teardownReaderWindow:oldWindow view:oldView notifyRust:NO];
        if (oldWindow) {
            oldWindow.delegate = nil;
            [oldWindow close];
        }
        if (oldId > 0) {
            [self rustReply:@{@"source": @"readerGenerationClosed", @"request": @(oldId)}];
        }
    }
    if (self.shellClosed) return;
    self.nextReaderId += 1;
    self.readerId = self.nextReaderId;
    NSRect frame = NSMakeRect(0, 0, 900, 680);
    self.readerView = [self makeWebView:frame];
    self.readerWindow = [self makeWindow:frame view:self.readerView kind:@"reader"];
    [self.readerWindow bind:NSTitleBinding toObject:self.readerView withKeyPath:@"title" options:nil];
    [self.readerWindow makeKeyAndOrderFront:nil];
    if (self.smoke.length) [self.readerWindow orderFrontRegardless];
    [self.readerView loadRequest:[NSURLRequest requestWithURL:self.readerEntry]];
}

- (void)showUnavailableLinkNotice {
    NSString *message = @"That local message link is unavailable.";
    self.lastLinkNotice = message;
    self.linkNoticeCount++;
    if (self.smoke.length || self.showingLinkNotice) return;
    self.showingLinkNotice = YES;
    NSAlert *alert = [NSAlert new];
    alert.alertStyle = NSAlertStyleInformational;
    alert.messageText = message;
    [alert addButtonWithTitle:@"OK"];
    if (self.window
        && !self.shellClosed
        && self.window.isVisible
        && !self.window.isMiniaturized
        && !self.hideMainAfterFullScreenExit
        && !self.window.attachedSheet) {
        [alert beginSheetModalForWindow:self.window completionHandler:^(__unused NSModalResponse resp) {
            self.showingLinkNotice = NO;
        }];
    } else {
        if (!self.smoke.length) [NSApp activateIgnoringOtherApps:YES];
        [alert runModal];
        self.showingLinkNotice = NO;
    }
}

- (void)openPendingMessageLink:(NSString *)rawUrl {
    NSDictionary *result = [self rustReply:@{
        @"source": @"openUrl",
        @"request": @{@"url": rawUrl ?: NSNull.null}
    }];
    if ([result[@"openReader"] boolValue]) {
        NSDictionary *target = [result[@"readerTarget"] isKindOfClass:NSDictionary.class] ? result[@"readerTarget"] : nil;
        self.liveReaderAccountId = [target[@"accountId"] isKindOfClass:NSString.class] ? target[@"accountId"] : nil;
        self.liveReaderMessageId = [target[@"messageId"] isKindOfClass:NSString.class] ? target[@"messageId"] : nil;
        self.lastReaderKeepUnread = [target[@"keepUnread"] boolValue];
        [self openReader];
    } else {
        [self showUnavailableLinkNotice];
    }
}

- (void)consumePendingMessageLinks {
    if (!self.pendingMessageLinks.count || !self.window || self.shellClosed) return;
    NSArray<NSString *> *queued = [self.pendingMessageLinks copy];
    [self.pendingMessageLinks removeAllObjects];
    for (NSString *rawUrl in queued) {
        [self openPendingMessageLink:rawUrl];
    }
}

- (void)application:(__unused NSApplication *)application openURLs:(NSArray<NSURL *> *)urls {
    if (!self.pendingMessageLinks) self.pendingMessageLinks = [NSMutableArray new];
    for (NSURL *url in urls) {
        if (![url isKindOfClass:NSURL.class]) continue;
        NSString *scheme = url.scheme.lowercaseString;
        if (![scheme isEqualToString:@"morrow-message"]) continue;
        NSString *raw = url.absoluteString;
        if (!raw.length) continue;
        if (self.pendingMessageLinks.count < 8) {
            [self.pendingMessageLinks addObject:raw];
        }
    }
    if (self.mainLoaded && !self.shellClosed) {
        [self consumePendingMessageLinks];
    }
}

- (WKWebView *)activeWebViewForMenu {
    NSWindow *key = NSApp.keyWindow;
    if (key && [key.contentView isKindOfClass:WKWebView.class]) {
        WKWebView *view = (WKWebView *)key.contentView;
        if ([self entryForView:view]) return view;
    }
    if (self.window && !self.shellClosed && self.webView && self.window.isVisible) return self.webView;
    return nil;
}

- (BOOL)validateMenuItem:(NSMenuItem *)item {
    if (item.action == @selector(previewReaderPdf:)) {
        return self.readerWindow && NSApp.keyWindow == self.readerWindow && !self.pdfWindow
            && !self.readerView.loading && !self.receiptPreparing;
    }
    if (item.action == @selector(printActiveView:)) {
        WKWebView *view = [self activeWebViewForMenu];
        return view != nil && !view.loading;
    }
    if (item.action == @selector(openSettingsMenu:) || item.action == @selector(newMailMenu:)) {
        return self.webView != nil && !self.shellClosed && self.mainLoaded;
    }
    if (item.action == @selector(findMenu:)) {
        if (NSApp.keyWindow && NSApp.keyWindow != self.window) {
            return NO;
        }
        return self.webView != nil && !self.shellClosed && self.mainLoaded;
    }
    if (item.action == @selector(reloadActiveView:) || item.action == @selector(resetPageZoom:)) {
        WKWebView *view = [self activeWebViewForMenu];
        return view != nil && view != self.pdfView;
    }
    if (item.action == @selector(zoomPageIn:)) {
        WKWebView *view = [self activeWebViewForMenu];
        return view != nil && view != self.pdfView && view.pageZoom < 3.0;
    }
    if (item.action == @selector(zoomPageOut:)) {
        WKWebView *view = [self activeWebViewForMenu];
        return view != nil && view != self.pdfView && view.pageZoom > 0.5;
    }
    return YES;
}

- (void)bringMainWindowForward {
    if (!self.window || self.shellClosed) return;
    self.hideMainAfterFullScreenExit = NO;
    if (self.window.isMiniaturized) [self.window deminiaturize:nil];
    if (!self.smoke.length) [NSApp activateIgnoringOtherApps:YES];
    [self.window makeKeyAndOrderFront:nil];
}

- (void)openAboutMenu:(id)sender {
    if (self.webView && !self.shellClosed && self.mainLoaded) {
        [self bringMainWindowForward];
        [self deliverBackgroundEvents:@[@{@"channel": @"host:menuAction", @"payload": @{@"action": @"about"}}]
                               target:@"main" targetId:nil];
        return;
    }
    [NSApp orderFrontStandardAboutPanel:sender];
}

- (void)openSettingsMenu:(__unused id)sender {
    if (!self.webView || self.shellClosed || !self.mainLoaded) return;
    [self bringMainWindowForward];
    [self deliverBackgroundEvents:@[@{@"channel": @"host:menuAction", @"payload": @{@"action": @"settings"}}]
                           target:@"main" targetId:nil];
}

- (void)newMailMenu:(__unused id)sender {
    if (!self.webView || self.shellClosed || !self.mainLoaded) return;
    [self bringMainWindowForward];
    [self deliverBackgroundEvents:@[@{@"channel": @"host:menuAction", @"payload": @{@"action": @"new-mail"}}]
                           target:@"main" targetId:nil];
}

- (void)findMenu:(__unused id)sender {
    if (!self.webView || self.shellClosed || !self.mainLoaded) return;
    [self bringMainWindowForward];
    [self deliverBackgroundEvents:@[@{@"channel": @"host:menuAction", @"payload": @{@"action": @"find"}}]
                           target:@"main" targetId:nil];
}

- (void)reloadActiveView:(__unused id)sender {
    WKWebView *view = [self activeWebViewForMenu];
    if (!view || view == self.pdfView) return;
    [view reload];
}

- (void)resetPageZoom:(__unused id)sender {
    WKWebView *view = [self activeWebViewForMenu];
    if (!view || view == self.pdfView) return;
    view.pageZoom = 1.0;
}

- (void)zoomPageIn:(__unused id)sender {
    WKWebView *view = [self activeWebViewForMenu];
    if (!view || view == self.pdfView) return;
    CGFloat next = MIN(3.0, round((view.pageZoom + 0.1) * 10.0) / 10.0);
    view.pageZoom = next;
}

- (void)zoomPageOut:(__unused id)sender {
    WKWebView *view = [self activeWebViewForMenu];
    if (!view || view == self.pdfView) return;
    CGFloat next = MAX(0.5, round((view.pageZoom - 0.1) * 10.0) / 10.0);
    view.pageZoom = next;
}

- (void)printActiveView:(__unused id)sender {
    WKWebView *view = [self activeWebViewForMenu];
    if (!view || view.loading) return;
    if (self.smoke.length) {
        if (self.liveSmoke) {
            self.smokePrintCount++;
        }
        return;
    }
    NSWindow *hostWindow = view.window ?: self.window;
    if (!hostWindow) return;
    NSPrintInfo *info = [NSPrintInfo.sharedPrintInfo copy];
    NSPrintOperation *op = [view printOperationWithPrintInfo:info];
    op.showsPrintPanel = YES;
    op.showsProgressPanel = YES;
    [op runOperationModalForWindow:hostWindow delegate:nil didRunSelector:NULL contextInfo:NULL];
}

- (void)arrangeReaderPairWindows {
    if (!self.readerWindow || self.shellClosed) return;
    NSWindow *companion = self.pdfWindow ?: self.window;
    if (!companion || companion == self.readerWindow) return;
    if (self.readerWindow.isMiniaturized) [self.readerWindow deminiaturize:nil];
    if (companion.isMiniaturized) [companion deminiaturize:nil];
    NSScreen *screen = self.readerWindow.screen ?: companion.screen ?: NSScreen.mainScreen ?: NSScreen.screens.firstObject;
    if (!screen) return;
    NSRect visible = screen.visibleFrame;
    if (visible.size.width < 2.0 || visible.size.height < 2.0) return;
    CGFloat leftWidth = floor(visible.size.width / 2.0);
    CGFloat rightWidth = visible.size.width - leftWidth;
    NSRect leftFrame = NSMakeRect(visible.origin.x, visible.origin.y, leftWidth, visible.size.height);
    NSRect rightFrame = NSMakeRect(visible.origin.x + leftWidth, visible.origin.y, rightWidth, visible.size.height);
    NSWindow *leftWindow = (companion == self.pdfWindow) ? self.readerWindow : companion;
    NSWindow *rightWindow = (companion == self.pdfWindow) ? companion : self.readerWindow;
    NSSize leftMaxContent = [leftWindow contentRectForFrameRect:leftFrame].size;
    NSSize rightMaxContent = [rightWindow contentRectForFrameRect:rightFrame].size;
    if (leftMaxContent.width > 0.0 && leftMaxContent.height > 0.0) {
        NSSize curMin = leftWindow.contentMinSize;
        if (curMin.width > leftMaxContent.width || curMin.height > leftMaxContent.height) {
            leftWindow.contentMinSize = NSMakeSize(MIN(curMin.width, leftMaxContent.width),
                                                   MIN(curMin.height, leftMaxContent.height));
        }
    }
    if (rightMaxContent.width > 0.0 && rightMaxContent.height > 0.0) {
        NSSize curMin = rightWindow.contentMinSize;
        if (curMin.width > rightMaxContent.width || curMin.height > rightMaxContent.height) {
            rightWindow.contentMinSize = NSMakeSize(MIN(curMin.width, rightMaxContent.width),
                                                    MIN(curMin.height, rightMaxContent.height));
        }
    }
    // Position readerWindow first so an attached child pdfWindow does not shift when reader moves.
    if (companion == self.pdfWindow) {
        [self.readerWindow setFrame:leftFrame display:YES];
        [companion setFrame:rightFrame display:YES];
    } else {
        [self.readerWindow setFrame:rightFrame display:YES];
        [companion setFrame:leftFrame display:YES];
    }
    [companion orderFront:nil];
    if (self.smoke.length) {
        [self.readerWindow orderFront:nil];
    } else {
        [self.readerWindow makeKeyAndOrderFront:nil];
    }
    [self saveWindowState:self.readerWindow kind:@"reader"];
    if (companion == self.window) {
        [self saveWindowState:self.window kind:@"main"];
    }
}

- (void)openPdfPreviewWithData:(NSData *)data {
    NSDictionary *started = [self rustReply:@{@"source": @"startReceiptPreview", @"request": @{@"byteLen": @(data.length)}}];
    if (started[@"error"]) {
        if (self.smoke.length) [self fail:started[@"error"]];
        else NSBeep();
        return;
    }
    self.pdfData = data;
    NSRect frame = NSMakeRect(0, 0, 860, 760);
    self.pdfView = [self makeWebView:frame persistent:NO];
    self.pdfWindow = [self makeWindow:frame view:self.pdfView kind:@"other"];
    self.pdfWindow.title = @"Message PDF preview";
    if (self.readerWindow) [self.readerWindow addChildWindow:self.pdfWindow ordered:NSWindowAbove];
    [self.pdfWindow makeKeyAndOrderFront:nil];
    if (self.smoke.length) [self.pdfWindow orderFrontRegardless];
    [self.pdfView loadRequest:[NSURLRequest requestWithURL:self.pdfEntry]];
}

- (void)clearReceiptRenderView {
    WKWebView *renderView = self.receiptRenderView;
    if (!renderView) return;
    renderView.navigationDelegate = nil;
    [renderView stopLoading];
    self.receiptRenderView = nil;
}

- (void)previewReceiptHtml:(NSString *)html {
    if (!html.length || self.pdfWindow || self.receiptRenderView) return;
    WKWebViewConfiguration *config = [WKWebViewConfiguration new];
    config.websiteDataStore = [WKWebsiteDataStore nonPersistentDataStore];
    config.defaultWebpagePreferences.allowsContentJavaScript = NO;
    WKWebView *renderView = [[WKWebView alloc] initWithFrame:NSMakeRect(0, 0, 794, 1123) configuration:config];
    renderView.navigationDelegate = self;
    self.receiptRenderView = renderView;
    [renderView loadHTMLString:html baseURL:nil];
}

- (void)closeSmokeReader {
    if (!self.readerWindow) {
        [self fail:@"Native Reader missing before close"];
        return;
    }
    if ([self windowShouldClose:self.readerWindow]) [self.readerWindow close];
    if (self.readerWindow) {
        [self fail:@"Native Reader did not close"];
        return;
    }
    self.smokeReadersClosed++;
}

- (void)startSmokeReaderPdfPreviewWithAttempt:(NSUInteger)attempt {
    if (self.shellClosed || !self.readerWindow || !self.readerView) return;
    if (self.readerView.loading) {
        if (attempt >= 80) {
            [self fail:@"Native Reader remained loading before PDF capture"];
            return;
        }
        __weak MorrowWebView *weakSelf = self;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 25 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
            [weakSelf startSmokeReaderPdfPreviewWithAttempt:attempt + 1];
        });
        return;
    }
    [self previewReaderPdf:nil];
}

- (void)previewReaderPdf:(__unused id)sender {
    WKWebView *reader = self.readerView;
    if (!reader || reader.loading || self.pdfWindow || self.receiptRenderView || self.receiptPreparing) {
        if (self.smoke.length && !self.shellClosed) {
            [self fail:@"Native Reader PDF preview could not start"];
        }
        return;
    }
    if (self.liveReaderAccountId.length && self.liveReaderMessageId.length) {
        self.receiptPreparing = YES;
        NSString *accountId = [self.liveReaderAccountId copy];
        NSString *emailId = [self.liveReaderMessageId copy];
        __weak MorrowWebView *weakSelf = self;
        NSString *probeScript =
            @"Boolean("
            "document.querySelector('#reader [data-action=\"plain-body\"][aria-pressed=\"true\"], "
            "#reader .reader-plain-toggle[aria-pressed=\"true\"]')"
            " || (document.querySelector('#reader .body.is-plain') && !document.querySelector('#reader .body.is-html'))"
            ")";
        [reader evaluateJavaScript:probeScript completionHandler:^(id result, __unused NSError *error) {
            MorrowWebView *strongSelf = weakSelf;
            if (!strongSelf) return;
            strongSelf.receiptPreparing = NO;
            if (strongSelf.shellClosed || reader != strongSelf.readerView
                || strongSelf.pdfWindow || strongSelf.receiptRenderView) {
                return;
            }
            if (![strongSelf.liveReaderAccountId isEqualToString:accountId]
                || ![strongSelf.liveReaderMessageId isEqualToString:emailId]) {
                return;
            }
            BOOL preferPlain = [result isKindOfClass:NSNumber.class] && [result boolValue];
            NSString *presentation = preferPlain ? @"plain" : @"html";
            NSDictionary *prepared = [strongSelf rustReply:@{@"source": @"prepareReceiptPdf", @"request": @{
                @"accountId": accountId,
                @"emailId": emailId,
                @"presentation": presentation
            }}];
            NSString *html = prepared[@"value"][@"html"];
            if ((![html isKindOfClass:NSString.class] || !html.length) && [presentation isEqualToString:@"html"]) {
                prepared = [strongSelf rustReply:@{@"source": @"prepareReceiptPdf", @"request": @{
                    @"accountId": accountId,
                    @"emailId": emailId,
                    @"presentation": @"plain"
                }}];
                html = prepared[@"value"][@"html"];
            }
            if ([html isKindOfClass:NSString.class] && html.length) {
                [strongSelf previewReceiptHtml:html];
            } else if (strongSelf.smoke.length) {
                [strongSelf fail:@"Could not prepare receipt PDF"];
            } else {
                NSBeep();
            }
        }];
        return;
    }
    [reader createPDFWithConfiguration:[WKPDFConfiguration new] completionHandler:^(NSData *data, NSError *error) {
        if (reader != self.readerView || self.pdfWindow) return;
        if (error || !data.length || data.length > 8 * 1024 * 1024) {
            if (self.smoke.length) [self fail:@"Could not capture the synthetic Reader PDF"];
            else NSBeep();
            return;
        }
        [self openPdfPreviewWithData:data];
    }];
}

- (void)handlePdf:(NSString *)channel reply:(void (^)(id, NSString *))reply {
    if ([channel isEqualToString:@"receipt-pdf:bytes"]) {
        reply(self.pdfDelivered ? NSNull.null : [self.pdfData base64EncodedStringWithOptions:0], nil);
        self.pdfDelivered = YES;
    } else if ([channel isEqualToString:@"receipt-pdf:ready"]) {
        self.pdfReady = self.pdfDelivered;
        reply(@(self.pdfReady), nil);
    } else if ([channel isEqualToString:@"receipt-pdf:cancel"]) {
        reply(NSNull.null, nil);
        [self.pdfWindow close];
        if (self.firstPdfPageChecked) {
            self.firstPdfPageChecked = NO;
            if (self.pdfWindow || !self.readerWindow) { [self fail:@"PDF cancel closed the wrong window"]; return; }
            fprintf(stderr, "WKWebView PDF preview, navigation and cancel passed\n");
            [self closeSmokeReader];
        }
    } else if ([channel isEqualToString:@"receipt-pdf:save"]) {
        if (!self.pdfReady || self.pdfSaving) {
            reply(@{}, nil);
            return;
        }
        self.pdfSaving = YES;
        NSWindow *window = self.pdfWindow;
        NSSavePanel *panel = [NSSavePanel savePanel];
        panel.nameFieldStringValue = @"message-receipt.pdf";
        [panel beginSheetModalForWindow:window completionHandler:^(NSModalResponse response) {
            if (window != self.pdfWindow) { reply(@{}, nil); return; }
            self.pdfSaving = NO;
            if (response != NSModalResponseOK || !panel.URL.isFileURL) { reply(@{}, nil); return; }
            if (![self.pdfData writeToURL:panel.URL options:NSDataWritingAtomic error:nil]) {
                reply(@{@"error": @"The PDF could not be saved. Try again."}, nil);
                return;
            }
            reply(@{}, nil);
            [window close];
        }];
    } else {
        reply(nil, @"Unsupported channel");
    }
}

- (void)cascadeSecondaryWindow:(NSWindow *)window {
    if (!window) return;
    NSMutableArray<NSValue *> *existingFrames = [NSMutableArray new];
    for (ComposeWindow *compose in self.composeWindows.allValues) {
        if (compose.window && compose.window != window) {
            [existingFrames addObject:[NSValue valueWithRect:compose.window.frame]];
        }
    }
    for (NSWindow *translate in self.translateWindows.allValues) {
        if (translate != window) {
            [existingFrames addObject:[NSValue valueWithRect:translate.frame]];
        }
    }
    if (self.readerWindow && self.readerWindow != window) {
        [existingFrames addObject:[NSValue valueWithRect:self.readerWindow.frame]];
    }
    NSScreen *screen = window.screen ?: self.window.screen ?: NSScreen.mainScreen ?: NSScreen.screens.firstObject;
    NSRect visible = screen ? screen.visibleFrame : window.frame;
    NSRect base = window.frame;
    CGFloat minX = NSMinX(visible);
    CGFloat maxX = MAX(minX, NSMaxX(visible) - base.size.width);
    CGFloat minY = NSMinY(visible);
    CGFloat maxY = MAX(minY, NSMaxY(visible) - base.size.height);
    CGFloat baseX = MIN(MAX(base.origin.x, minX), maxX);
    CGFloat baseY = MIN(MAX(base.origin.y, minY), maxY);
    if (!existingFrames.count) {
        [window setFrameOrigin:NSMakePoint(baseX, baseY)];
        return;
    }
    NSUInteger count = existingFrames.count;
    NSPoint chosen = NSMakePoint(baseX, baseY);
    for (NSUInteger attempt = 0; attempt < 16; attempt++) {
        NSUInteger idx = count + attempt;
        NSUInteger step = idx % 8;
        CGFloat candX = baseX + 28.0 * (CGFloat)step;
        CGFloat candY = baseY - 28.0 * (CGFloat)step;
        if (candX > maxX || candY < minY) {
            CGFloat wrapOffset = 20.0 * (CGFloat)((step % 4) + (attempt >= 8 ? 1 : 0));
            candX = baseX + wrapOffset;
            candY = baseY - wrapOffset;
        }
        candX = MIN(MAX(candX, minX), maxX);
        candY = MIN(MAX(candY, minY), maxY);
        BOOL overlaps = NO;
        for (NSValue *val in existingFrames) {
            NSRect other = val.rectValue;
            if (fabs(candX - other.origin.x) < 10.0 && fabs(candY - other.origin.y) < 10.0) {
                overlaps = YES;
                break;
            }
        }
        chosen = NSMakePoint(candX, candY);
        if (!overlaps) break;
    }
    [window setFrameOrigin:chosen];
}

- (void)openCompose:(NSDictionary *)info {
    NSScreen *screen = self.window.screen ?: NSScreen.mainScreen ?: NSScreen.screens.firstObject;
    NSRect visible = screen ? screen.visibleFrame : NSMakeRect(0, 0, 1200, 900);
    CGFloat maxW = visible.size.width > 84.0 ? MAX(720.0, visible.size.width - 84.0) : visible.size.width;
    CGFloat maxH = visible.size.height > 84.0 ? MAX(560.0, visible.size.height - 84.0) : visible.size.height;
    NSRect frame = NSMakeRect(0, 0, MIN(1200.0, MIN(visible.size.width, maxW)), MIN(900.0, MIN(visible.size.height, maxH)));
    ComposeWindow *compose = [ComposeWindow new];
    compose.view = [self makeWebView:frame];
    compose.window = [self makeWindow:frame view:compose.view];
    compose.window.contentMinSize = NSMakeSize(MIN(720, frame.size.width), MIN(560, frame.size.height));
    compose.window.title = info[@"title"];
    [self cascadeSecondaryWindow:compose.window];
    self.composeWindows[info[@"id"]] = compose;
    [compose.window makeKeyAndOrderFront:nil];
    if (self.smoke.length) [compose.window orderFrontRegardless];
    [compose.view loadRequest:[NSURLRequest requestWithURL:self.composeEntry]];
}

- (void)openTranslate:(NSDictionary *)info {
    if ([info[@"previous"] isKindOfClass:NSNumber.class]) [self.translateWindows[info[@"previous"]] close];
    NSScreen *screen = self.window.screen ?: NSScreen.mainScreen ?: NSScreen.screens.firstObject;
    NSRect visible = screen ? screen.visibleFrame : NSMakeRect(0, 0, 1100, 760);
    CGFloat maxW = visible.size.width > 84.0 ? MAX(760.0, visible.size.width - 84.0) : visible.size.width;
    CGFloat maxH = visible.size.height > 84.0 ? MAX(480.0, visible.size.height - 84.0) : visible.size.height;
    NSRect frame = NSMakeRect(0, 0, MIN(1100.0, MIN(visible.size.width, maxW)), MIN(760.0, MIN(visible.size.height, maxH)));
    WKWebView *view = [self makeWebView:frame];
    NSWindow *window = [self makeWindow:frame view:view];
    window.contentMinSize = NSMakeSize(MIN(760, frame.size.width), MIN(480, frame.size.height));
    window.title = info[@"title"];
    [self cascadeSecondaryWindow:window];
    self.translateWindows[info[@"id"]] = window;
    [window makeKeyAndOrderFront:nil];
    if (self.smoke.length) [window orderFrontRegardless];
    [view loadRequest:[NSURLRequest requestWithURL:self.translateEntry]];
}

- (NSNumber *)translateIDForWindow:(NSWindow *)window {
    for (NSNumber *identifier in self.translateWindows) {
        if (self.translateWindows[identifier] == window) return identifier;
    }
    return nil;
}

- (NSNumber *)composeIDForWindow:(NSWindow *)window {
    for (NSNumber *identifier in self.composeWindows) {
        if (self.composeWindows[identifier].window == window) return identifier;
    }
    return nil;
}

- (void)requestComposeClose:(ComposeWindow *)compose {
    compose.closeRequested = YES;
    if (!compose.ready || compose.view.loading) return;
    compose.closeRequested = NO;
    [compose.window makeKeyAndOrderFront:nil];
    [compose.view evaluateJavaScript:@"window.__morrowFixtureRequestComposeClose()" completionHandler:nil];
}

- (BOOL)windowShouldClose:(NSWindow *)window {
    NSNumber *identifier = [self composeIDForWindow:window];
    if (identifier) {
        [self requestComposeClose:self.composeWindows[identifier]];
        return NO;
    }
    if (!self.terminating && (window == self.readerWindow || window == self.pdfWindow)) {
        if (window.attachedSheet || (window == self.readerWindow && self.pdfWindow.attachedSheet)) {
            NSBeep();
            return NO;
        }
    }
    if (window == self.window && !self.terminating) {
        if (window.attachedSheet) {
            NSBeep();
            return NO;
        }
        if (window.styleMask & NSWindowStyleMaskFullScreen) {
            if (!self.hideMainAfterFullScreenExit) {
                self.hideMainAfterFullScreenExit = YES;
                [window toggleFullScreen:nil];
            }
            return NO;
        }
        [self saveWindowState:self.window kind:@"main"];
        [self.window orderOut:nil];
        return NO;
    }
    return YES;
}

- (void)syncMainFullScreenDataset:(BOOL)inFullScreen {
    self.mainInFullScreen = inFullScreen;
    if (!self.webView || self.shellClosed || ![self entryForView:self.webView]) return;
    NSString *value = inFullScreen ? @"1" : @"";
    [self.webView callAsyncJavaScript:
        @"const root = document.documentElement;\n"
         "if (!root) return;\n"
         "root.dataset.macosFullscreen = value;\n"
         "if (root.dataset.macosTitlebar === 'inset' && value !== '1' && root.dataset.nav !== 'expanded') {\n"
         "  root.style.setProperty('--rail-w', '78px');\n"
         "} else if (root.style.getPropertyValue('--rail-w')) {\n"
         "  root.style.removeProperty('--rail-w');\n"
         "}"
                            arguments:@{@"value": value}
                              inFrame:nil
                       inContentWorld:WKContentWorld.pageWorld
                    completionHandler:nil];
}

- (void)windowDidEnterFullScreen:(NSNotification *)notification {
    if (notification.object != self.window) return;
    [self syncMainFullScreenDataset:YES];
}

- (void)windowDidExitFullScreen:(NSNotification *)notification {
    if (notification.object != self.window) return;
    [self syncMainFullScreenDataset:NO];
    BOOL shouldHide = self.hideMainAfterFullScreenExit;
    self.hideMainAfterFullScreenExit = NO;
    if (shouldHide && !self.shellClosed && !self.terminating && !self.window.attachedSheet) {
        [self saveWindowState:self.window kind:@"main"];
        [self.window orderOut:nil];
    }
}

- (void)windowDidFailToExitFullScreen:(NSWindow *)window {
    if (window == self.window) {
        self.hideMainAfterFullScreenExit = NO;
    }
}

- (void)cancelPendingRepliesForWebView:(WKWebView *)view reason:(NSString *)reason {
    [self.pendingLock lock];
    NSMutableArray<NSNumber *> *keys = [NSMutableArray new];
    NSMutableArray<PendingWebReply *> *cancelled = [NSMutableArray new];
    for (NSNumber *key in self.pendingAsync) {
        PendingWebReply *item = self.pendingAsync[key];
        if (!view || item.webView == view || item.webView == nil) {
            [keys addObject:key];
            [cancelled addObject:item];
        }
    }
    if (keys.count) {
        [self.pendingAsync removeObjectsForKeys:keys];
    }
    [self.pendingLock unlock];
    NSString *msg = reason ?: @"Window closed";
    for (PendingWebReply *item in cancelled) {
        if (item.replyHandler) {
            void (^handler)(id, NSString *) = item.replyHandler;
            item.replyHandler = nil;
            handler(nil, msg);
        }
    }
}

- (void)releaseView:(WKWebView *)view fromWindow:(NSWindow *)window {
    if (view) {
        [self.webViewRecoveryState removeObjectForKey:[NSValue valueWithNonretainedObject:view]];
    }
    [self cancelPendingRepliesForWebView:view reason:@"Window closed"];
    [view.configuration.userContentController removeScriptMessageHandlerForName:@"morrow"
        contentWorld:WKContentWorld.pageWorld];
    if ([view isKindOfClass:MorrowInsetTitlebarWebView.class]) {
        [view.configuration.userContentController removeScriptMessageHandlerForName:@"morrowTitlebar"
            contentWorld:WKContentWorld.defaultClientWorld];
    }
    view.navigationDelegate = nil;
    view.UIDelegate = nil;
    [view stopLoading];
    window.contentView = nil;
}

- (void)windowWillClose:(NSNotification *)notification {
    NSWindow *closingWindow = [notification.object isKindOfClass:NSWindow.class] ? (NSWindow *)notification.object : nil;
    if (closingWindow && closingWindow.attachedSheet) {
        [closingWindow endSheet:closingWindow.attachedSheet returnCode:NSModalResponseCancel];
    }
    if (notification.object == self.pdfWindow) {
        NSWindow *window = self.pdfWindow;
        [self rustReply:@{@"source": @"cancelReceiptPreview"}];
        [self.readerWindow removeChildWindow:window];
        [self releaseView:self.pdfView fromWindow:window];
        self.pdfView = nil;
        self.pdfWindow = nil;
        self.pdfData = nil;
        self.pdfNavigationStarted = NO;
        self.pdfDelivered = NO;
        self.pdfReady = NO;
        self.pdfSaving = NO;
        if (window.attachedSheet) [window endSheet:window.attachedSheet returnCode:NSModalResponseCancel];
        return;
    }
    if (notification.object == self.readerWindow) {
        [self teardownReaderWindow:self.readerWindow view:self.readerView notifyRust:YES];
        return;
    }
    NSNumber *translateID = [self translateIDForWindow:notification.object];
    if (translateID) {
        NSWindow *window = self.translateWindows[translateID];
        [self.translateWindows removeObjectForKey:translateID];
        [self.translateSmoke removeObjectForKey:translateID];
        [self releaseView:(WKWebView *)window.contentView fromWindow:window];
        [self rustReply:@{@"source": @"translateClosed", @"request": translateID}];
        if (self.shellClosed && !self.composeWindows.count && !self.translateWindows.count) [self stop];
        return;
    }
    NSNumber *identifier = [self composeIDForWindow:notification.object];
    if (identifier) {
        ComposeWindow *compose = self.composeWindows[identifier];
        [self.composeWindows removeObjectForKey:identifier];
        [self releaseView:compose.view fromWindow:compose.window];
        [self rustReply:@{@"source": @"composeClosed", @"request": identifier}];
    } else {
        [self saveWindowState:self.window kind:@"main"];
        [self clearReceiptRenderView];
        self.shellClosed = YES;
        [self.readerWindow close];
        [self releaseView:self.webView fromWindow:self.window];
        self.webView = nil;
    }
    if (self.shellClosed && !self.composeWindows.count && !self.translateWindows.count) [self stop];
}

- (NSApplicationTerminateReply)applicationShouldTerminate:(__unused NSApplication *)sender {
    self.hideMainAfterFullScreenExit = NO;
    if (self.stdinClosed) return NSTerminateNow;
    if (self.composeWindows.count) {
        [self rustReply:@{@"source": @"cancelPendingUpdate"}];
        for (ComposeWindow *compose in self.composeWindows.allValues) {
            [compose.window performClose:nil];
        }
        return NSTerminateCancel;
    }
    if ((self.liveMode || self.liveSmoke) && !self.shellClosed && self.mainLoaded) {
        NSDictionary *check = [self rustReply:@{@"source": @"beforeQuit"}];
        NSDictionary *val = [check[@"value"] isKindOfClass:NSDictionary.class] ? check[@"value"] : nil;
        if (val && ![val[@"allowQuit"] boolValue]) {
            NSDictionary *resume = [val[@"updateResume"] isKindOfClass:NSDictionary.class] ? val[@"updateResume"] : nil;
            NSDictionary *prompt = [val[@"prompt"] isKindOfClass:NSDictionary.class] ? val[@"prompt"] : nil;
            NSString *nonce = [prompt[@"nonce"] isKindOfClass:NSString.class] ? prompt[@"nonce"] : nil;
            if (prompt && nonce.length) {
                self.pendingQuitNonce = nonce;
                self.pendingQuitShown = NO;
                [self bringMainWindowForward];
                NSMutableArray *events = [NSMutableArray new];
                if (resume) {
                    [events addObject:@{@"channel": @"host:updateResume", @"payload": resume}];
                }
                [events addObject:@{@"channel": @"app:confirmQuitScheduled", @"payload": prompt}];
                [self deliverBackgroundEvents:events target:@"main" targetId:nil];
                NSString *watchedNonce = nonce;
                __weak MorrowWebView *weakSelf = self;
                dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
                    MorrowWebView *strongSelf = weakSelf;
                    if (!strongSelf || strongSelf.shellClosed) return;
                    if (![strongSelf.pendingQuitNonce isEqualToString:watchedNonce] || strongSelf.pendingQuitShown) return;
                    strongSelf.pendingQuitNonce = nil;
                    [strongSelf deliverBackgroundEvents:@[@{@"channel": @"app:dismissQuitScheduled", @"payload": @{@"nonce": watchedNonce}}]
                                                 target:@"main" targetId:nil];
                    [strongSelf rustReply:@{@"source": @"quitPromptTimeout", @"request": @{@"nonce": watchedNonce}}];
                    if (strongSelf.smoke.length) return;
                    NSAlert *alert = [NSAlert new];
                    alert.alertStyle = NSAlertStyleWarning;
                    alert.messageText = @"Scheduled messages are still pending";
                    alert.informativeText = @"Scheduled messages will not send while Morrow Mail is closed.";
                    [alert addButtonWithTitle:@"Stay Open"];
                    [alert addButtonWithTitle:@"Quit Anyway"];
                    if ([alert runModal] == NSAlertSecondButtonReturn) {
                        [strongSelf rustReply:@{@"source": @"confirmQuitAnyway"}];
                        [NSApp terminate:nil];
                    } else {
                        [strongSelf rustReply:@{@"source": @"cancelPendingUpdate"}];
                    }
                });
            } else {
                [self bringMainWindowForward];
            }
            return NSTerminateCancel;
        }
    }
    self.terminating = YES;
    for (NSWindow *window in self.translateWindows.allValues) {
        [window close];
    }
    if (!self.shellClosed && self.window) {
        [self.window close];
    }
    return NSTerminateNow;
}

- (BOOL)applicationShouldTerminateAfterLastWindowClosed:(__unused NSApplication *)sender {
    return NO;
}

- (BOOL)applicationShouldHandleReopen:(__unused NSApplication *)sender hasVisibleWindows:(BOOL)flag {
    if (self.shellClosed || !self.window) return NO;
    if (!flag || !self.window.isVisible || self.window.isMiniaturized) {
        [self bringMainWindowForward];
    }
    return YES;
}

- (void)stop {
    [self cancelPendingRepliesForWebView:nil reason:@"Bridge closed"];
    if (self.smokeScratchDir.length) {
        [NSFileManager.defaultManager removeItemAtPath:self.smokeScratchDir error:nil];
        self.smokeScratchDir = nil;
    }
    if (self.smokeActivity) {
        [NSProcessInfo.processInfo endActivity:self.smokeActivity];
        self.smokeActivity = nil;
    }
    [NSApp stop:nil];
    // Async WebKit callbacks can close the window while AppKit is waiting for an event.
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:0 context:nil subtype:0 data1:0 data2:0] atStart:NO];
}

- (void)fail:(NSString *)message {
    fprintf(stderr, "%s\n", message.UTF8String);
    self.status = 1;
    self.terminating = YES;
    self.hideMainAfterFullScreenExit = NO;
    [self clearReceiptRenderView];
    for (ComposeWindow *compose in self.composeWindows.allValues) [compose.window close];
    for (NSWindow *window in self.translateWindows.allValues) [window close];
    if (!self.shellClosed) [self.window close];
    else [self stop];
}

- (NSURL *)entryForView:(WKWebView *)view {
    if (!view) return nil;
    if (view == self.webView) return self.entry;
    if (view == self.readerView) return self.readerEntry;
    if (view == self.pdfView) return self.pdfEntry;
    if ([self translateIDForWindow:view.window]) return self.translateEntry;
    if ([self composeIDForWindow:view.window]) return self.composeEntry;
    return nil;
}

- (BOOL)isTrustedUIWebView:(WKWebView *)webView frame:(WKFrameInfo *)frame {
    NSURL *entry = [self entryForView:webView];
    return entry && webView != self.pdfView && frame.mainFrame
        && [frame.request.URL isEqual:entry] && [webView.URL isEqual:entry];
}

- (NSURL *)validatedExternalBrowserURL:(NSString *)rawUrl {
    if (![rawUrl isKindOfClass:NSString.class] || !rawUrl.length || rawUrl.length > 4096) {
        return nil;
    }
    NSCharacterSet *whitespace = [NSCharacterSet whitespaceAndNewlineCharacterSet];
    for (NSUInteger i = 0; i < rawUrl.length; i++) {
        unichar ch = [rawUrl characterAtIndex:i];
        if (ch <= 0x1F || ch == 0x7F || [whitespace characterIsMember:ch]) {
            return nil;
        }
    }
    NSURL *nsUrl = [NSURL URLWithString:rawUrl];
    if (!nsUrl || ![nsUrl.scheme.lowercaseString isEqualToString:@"https"]
        || !nsUrl.host.length || nsUrl.user || nsUrl.password) {
        return nil;
    }
    return nsUrl;
}

- (void)openExternalBrowserURLString:(NSString *)rawUrl {
    if (self.smoke.length) return;
    NSURL *nsUrl = [self validatedExternalBrowserURL:rawUrl];
    if (!nsUrl) return;
    if (@available(macOS 14.0, *)) {
        NSURL *appUrl = [NSWorkspace.sharedWorkspace URLForApplicationToOpenURL:nsUrl];
        NSString *bundleId = appUrl ? [NSBundle bundleWithURL:appUrl].bundleIdentifier : nil;
        if (bundleId.length) {
            [NSApp yieldActivationToApplicationWithBundleIdentifier:bundleId];
        }
    }
    NSWorkspaceOpenConfiguration *config = [NSWorkspaceOpenConfiguration configuration];
    config.activates = YES;
    config.promptsUserIfNeeded = YES;
    [NSWorkspace.sharedWorkspace openURL:nsUrl
                           configuration:config
                       completionHandler:^(NSRunningApplication *app, NSError *error) {
        if (error || !app) {
            if (error) {
                fprintf(stderr, "openExternalUrl failed (%s:%ld)\n",
                    error.domain.UTF8String ?: "unknown", (long)error.code);
            }
            return;
        }
        dispatch_async(dispatch_get_main_queue(), ^{
            if (app.isHidden) {
                [app unhide];
            }
            if (@available(macOS 14.0, *)) {
                [NSApp yieldActivationToApplication:app];
                [app activateFromApplication:NSRunningApplication.currentApplication
                                     options:NSApplicationActivateAllWindows];
            } else {
                [app activateWithOptions:NSApplicationActivateAllWindows];
            }
        });
    }];
}

- (void)openExternalLink:(NSString *)raw pending:(PendingWebReply *)pending {
    if (!raw.length || raw.length > 4096) {
        if (pending.replyHandler) pending.replyHandler(nil, @"Invalid external link address.");
        return;
    }
    NSDictionary *request = @{
        @"source": @"openExternalLink",
        @"request": @{@"url": raw}
    };
    if (pending) {
        [self sendAsyncRequest:request pending:pending];
    } else {
        NSDictionary *result = [self rustReply:request];
        if (![result[@"value"] isEqual:@YES]) fprintf(stderr, "External link rejected by host\n");
    }
}

- (void)webView:(WKWebView *)webView runJavaScriptAlertPanelWithMessage:(NSString *)message
    initiatedByFrame:(WKFrameInfo *)frame completionHandler:(void (^)(void))completionHandler {
    if (![self isTrustedUIWebView:webView frame:frame] || self.smoke.length) {
        completionHandler();
        return;
    }
    NSString *msg = message ?: @"";
    if (msg.length > 2048) {
        msg = [[msg substringToIndex:2048] stringByAppendingString:@"…"];
    }
    NSAlert *alert = [NSAlert new];
    alert.alertStyle = NSAlertStyleInformational;
    alert.messageText = msg;
    [alert addButtonWithTitle:@"OK"];
    if (webView.window) {
        [alert beginSheetModalForWindow:webView.window completionHandler:^(__unused NSModalResponse resp) {
            completionHandler();
        }];
    } else {
        [alert runModal];
        completionHandler();
    }
}

- (void)webView:(WKWebView *)webView runJavaScriptConfirmPanelWithMessage:(NSString *)message
    initiatedByFrame:(WKFrameInfo *)frame completionHandler:(void (^)(BOOL result))completionHandler {
    if (![self isTrustedUIWebView:webView frame:frame]) {
        completionHandler(NO);
        return;
    }
    NSString *msg = message ?: @"";
    if (msg.length > 2048) {
        msg = [[msg substringToIndex:2048] stringByAppendingString:@"…"];
    }
    if (self.smoke.length) {
        self.smokeLastConfirmMessage = msg;
        if (self.liveSmoke && self.smokeConfirmQueue.count) {
            BOOL answer = [self.smokeConfirmQueue.firstObject boolValue];
            [self.smokeConfirmQueue removeObjectAtIndex:0];
            completionHandler(answer);
        } else {
            completionHandler(NO);
        }
        return;
    }
    NSAlert *alert = [NSAlert new];
    alert.alertStyle = NSAlertStyleInformational;
    alert.messageText = msg;
    [alert addButtonWithTitle:@"OK"];
    [alert addButtonWithTitle:@"Cancel"];
    if (webView.window) {
        [alert beginSheetModalForWindow:webView.window completionHandler:^(NSModalResponse resp) {
            completionHandler(resp == NSAlertFirstButtonReturn);
        }];
    } else {
        completionHandler([alert runModal] == NSAlertFirstButtonReturn);
    }
}

- (void)webView:(WKWebView *)webView runOpenPanelWithParameters:(WKOpenPanelParameters *)parameters
    initiatedByFrame:(WKFrameInfo *)frame completionHandler:(void (^)(NSArray<NSURL *> *URLs))completionHandler {
    if (![self isTrustedUIWebView:webView frame:frame]) {
        completionHandler(nil);
        return;
    }
    if (self.smoke.length) self.smokeOpenPanelCount++;
    BOOL allowDirs = parameters.allowsDirectories;
    BOOL allowMulti = parameters.allowsMultipleSelection;
    if (self.smoke.length) {
        if (self.liveSmoke && self.smokeOpenPanelQueue.count) {
            id entry = self.smokeOpenPanelQueue.firstObject;
            [self.smokeOpenPanelQueue removeObjectAtIndex:0];
            if ([entry isKindOfClass:NSArray.class]) {
                NSMutableArray<NSURL *> *urls = [NSMutableArray new];
                for (id item in (NSArray *)entry) {
                    if (![item isKindOfClass:NSString.class]) continue;
                    NSString *p = (NSString *)item;
                    if (isSafeRegularSingleLinkFile(p) || (allowDirs && isSafeRegularDir(p))) {
                        [urls addObject:[NSURL fileURLWithPath:p]];
                        if (!allowMulti) break;
                    }
                }
                completionHandler(urls.count ? urls : nil);
                return;
            }
        }
        completionHandler(nil);
        return;
    }
    NSOpenPanel *panel = [NSOpenPanel openPanel];
    panel.resolvesAliases = NO;
    panel.canChooseFiles = YES;
    panel.canChooseDirectories = allowDirs;
    panel.allowsMultipleSelection = allowMulti;
    void (^handleResponse)(NSModalResponse) = ^(NSModalResponse response) {
        if (response != NSModalResponseOK) {
            completionHandler(nil);
            return;
        }
        NSMutableArray<NSURL *> *urls = [NSMutableArray new];
        for (NSURL *url in panel.URLs) {
            if (!url.isFileURL || !url.path.length) continue;
            if (isSafeRegularSingleLinkFile(url.path) || (allowDirs && isSafeRegularDir(url.path))) {
                [urls addObject:url];
                if (!allowMulti) break;
            }
        }
        completionHandler(urls.count ? urls : nil);
    };
    if (webView.window) {
        [panel beginSheetModalForWindow:webView.window completionHandler:handleResponse];
    } else {
        handleResponse([panel runModal]);
    }
}

- (WKWebView *)webView:(WKWebView *)webView createWebViewWithConfiguration:(__unused WKWebViewConfiguration *)configuration
    forNavigationAction:(WKNavigationAction *)navigationAction windowFeatures:(__unused WKWindowFeatures *)windowFeatures {
    if ([self isTrustedUIWebView:webView frame:navigationAction.sourceFrame]) {
        [self openExternalLink:navigationAction.request.URL.absoluteString pending:nil];
    }
    return nil;
}

- (void)webViewDidClose:(WKWebView *)webView {
    if (!webView || webView == self.webView) return;
    NSWindow *win = webView.window;
    if (win) [win performClose:nil];
}

- (void)webView:(WKWebView *)webView decidePolicyForNavigationAction:(WKNavigationAction *)action
    decisionHandler:(void (^)(WKNavigationActionPolicy))decide {
    if (webView == self.receiptRenderView) {
        BOOL allowed = action.targetFrame.mainFrame && [action.request.URL.absoluteString isEqualToString:@"about:blank"];
        decide(allowed ? WKNavigationActionPolicyAllow : WKNavigationActionPolicyCancel);
        return;
    }
    if (!action.targetFrame) {
        BOOL allowCreate = [self isTrustedUIWebView:webView frame:action.sourceFrame];
        decide(allowCreate ? WKNavigationActionPolicyAllow : WKNavigationActionPolicyCancel);
        return;
    }
    BOOL trusted = action.targetFrame.mainFrame && [action.request.URL isEqual:[self entryForView:webView]];
    if (trusted && webView == self.pdfView) {
        trusted = !self.pdfNavigationStarted;
        self.pdfNavigationStarted = YES;
    }
    if (!trusted && action.navigationType == WKNavigationTypeLinkActivated
        && [self isTrustedUIWebView:webView frame:action.sourceFrame]) {
        [self openExternalLink:action.request.URL.absoluteString pending:nil];
    }
    decide(trusted ? WKNavigationActionPolicyAllow : WKNavigationActionPolicyCancel);
}

- (void)webView:(WKWebView *)webView startURLSchemeTask:(id<WKURLSchemeTask>)task {
    NSURL *url = task.request.URL;
    NSString *path = url.path;
    NSDictionary *mimeTypes = @{
        @"html": @"text/html", @"js": @"application/javascript", @"css": @"text/css",
        @"svg": @"image/svg+xml", @"json": @"application/json", @"png": @"image/png",
        @"gif": @"image/gif", @"woff2": @"font/woff2"
    };
    NSString *file = path.length > 1
        ? [[self.root stringByAppendingPathComponent:[path substringFromIndex:1]]
                stringByResolvingSymlinksInPath].stringByStandardizingPath
        : @"";
    BOOL asset = [file hasPrefix:[self.root stringByAppendingString:@"/renderer/"]]
        || [file hasPrefix:[self.root stringByAppendingString:@"/shared/"]]
        || [file hasPrefix:[self.root stringByAppendingString:@"/resources/"]];
    NSArray *pdfPaths = @[@"/renderer/receipt-pdf-preview.html", @"/renderer/receipt-pdf-preview.css",
                          @"/renderer/receipt-pdf-preview.js", @"/renderer/pdf-preview.bundle.js"];
    NSString *mime = mimeTypes[file.pathExtension];
    BOOL pdfResourceRequest = webView == self.pdfView && ![pdfPaths containsObject:path];
    if (pdfResourceRequest) {
        NSString *pdfResource = @"\\A/renderer/vendor/pdfjs/(?:cmaps/[A-Za-z0-9_-]+\\.bcmap|standard_fonts/[A-Za-z0-9_-]+\\.(?:pfb|ttf))\\z";
        asset = asset && path
            && [path rangeOfString:pdfResource options:NSRegularExpressionSearch].location != NSNotFound
            && [file isEqualToString:[self.root stringByAppendingString:path]];
        mime = @"application/octet-stream";
    }
    if (webView != self.pdfView && [url isEqual:self.pdfEntry]) asset = NO;
    BOOL local = [url.host isEqualToString:@"local"] && !url.user && !url.password
        && !url.port && (!url.query || [url isEqual:self.readerEntry] || [url isEqual:self.composeEntry] || [url isEqual:self.translateEntry])
        && [task.request.HTTPMethod isEqualToString:@"GET"];
    NSData *data = local && asset && mime ? [NSData dataWithContentsOfFile:file] : nil;
    if (!data) {
        [task didFailWithError:[NSError errorWithDomain:NSURLErrorDomain code:NSURLErrorFileDoesNotExist
            userInfo:nil]];
        return;
    }
    NSURLResponse *response = pdfResourceRequest
        ? [[NSHTTPURLResponse alloc] initWithURL:url statusCode:200 HTTPVersion:nil
            headerFields:@{@"Content-Type": mime}]
        : [[NSURLResponse alloc] initWithURL:url MIMEType:mime
            expectedContentLength:(NSInteger)data.length textEncodingName:nil];
    [task didReceiveResponse:response];
    [task didReceiveData:data];
    [task didFinish];
}

- (void)webView:(__unused WKWebView *)webView stopURLSchemeTask:(__unused id<WKURLSchemeTask>)task {}

- (BOOL)writeRawPrefix:(NSData *)prefix
                  body:(NSData *)body
            bodyOffset:(NSUInteger)bodyOffset
                suffix:(NSData *)suffix {
    if (self.stdoutClosed) return NO;
    BOOL ok = YES;
    if (prefix.length) {
        ok = fwrite(prefix.bytes, 1, prefix.length, stdout) == prefix.length;
    }
    if (ok && body.length > bodyOffset) {
        const uint8_t *bytes = (const uint8_t *)body.bytes + bodyOffset;
        NSUInteger remaining = body.length - bodyOffset;
        ok = fwrite(bytes, 1, remaining, stdout) == remaining;
    }
    if (ok && suffix.length) {
        ok = fwrite(suffix.bytes, 1, suffix.length, stdout) == suffix.length;
    }
    if (ok) {
        ok = fflush(stdout) != EOF;
    }
    if (!ok) {
        self.stdoutClosed = YES;
    }
    return ok;
}

- (void)enqueueRequestData:(NSData *)reqData
                    withId:(NSNumber *)reqId
                 onFailure:(void (^)(void))onFailure {
    NSData *prefix = nil;
    NSData *body = nil;
    NSUInteger bodyOffset = 0;
    NSData *suffix = nil;
    if (reqData.length == 2) {
        NSString *line = [NSString stringWithFormat:@"{\"requestId\":%llu}\n",
            reqId.unsignedLongLongValue];
        prefix = [line dataUsingEncoding:NSUTF8StringEncoding];
    } else {
        NSString *head = [NSString stringWithFormat:@"{\"requestId\":%llu,",
            reqId.unsignedLongLongValue];
        prefix = [head dataUsingEncoding:NSUTF8StringEncoding];
        body = reqData;
        bodyOffset = 1;
        static const uint8_t kNewline = '\n';
        suffix = [NSData dataWithBytes:&kNewline length:1];
    }
    dispatch_async(self.stdoutQueue, ^{
        if (![self writeRawPrefix:prefix body:body bodyOffset:bodyOffset suffix:suffix]) {
            if (onFailure) onFailure();
        }
    });
}

- (void)failAsyncPendingWithId:(NSNumber *)reqId {
    [self.pendingLock lock];
    PendingWebReply *removed = self.pendingAsync[reqId];
    if (removed) [self.pendingAsync removeObjectForKey:reqId];
    [self.pendingLock unlock];
    if (removed) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (removed.replyHandler) {
                void (^handler)(id, NSString *) = removed.replyHandler;
                removed.replyHandler = nil;
                handler(nil, @"Rust bridge failed");
            }
        });
    }
}

- (NSDictionary *)rustReply:(NSDictionary *)request {
    if (![request isKindOfClass:NSDictionary.class]
        || ![NSJSONSerialization isValidJSONObject:request]) {
        return nil;
    }
    NSData *reqData = [NSJSONSerialization dataWithJSONObject:request options:0 error:nil];
    if (!reqData || reqData.length < 2 || ((const uint8_t *)reqData.bytes)[0] != '{') {
        return nil;
    }

    [self.pendingLock lock];
    if (self.stdinClosed) {
        [self.pendingLock unlock];
        return nil;
    }
    self.nextRequestId++;
    NSNumber *reqId = @(self.nextRequestId);
    SyncRustWaiter *waiter = [SyncRustWaiter new];
    self.syncWaiters[reqId] = waiter;
    // Enqueue while holding pendingLock to guarantee strict FIFO wire ordering by requestId.
    [self enqueueRequestData:reqData withId:reqId onFailure:^{
        [self.pendingLock lock];
        SyncRustWaiter *failed = self.syncWaiters[reqId];
        if (failed) [self.syncWaiters removeObjectForKey:reqId];
        [self.pendingLock unlock];
        if (failed) [failed completeWithResult:nil];
    }];
    [self.pendingLock unlock];

    return [waiter waitForResult];
}

- (void)sendAsyncRequest:(NSDictionary *)request pending:(PendingWebReply *)pending {
    NSData *reqData = ([request isKindOfClass:NSDictionary.class]
        && [NSJSONSerialization isValidJSONObject:request])
        ? [NSJSONSerialization dataWithJSONObject:request options:0 error:nil]
        : nil;
    if (!reqData || reqData.length < 2 || ((const uint8_t *)reqData.bytes)[0] != '{') {
        if (pending.replyHandler) {
            void (^handler)(id, NSString *) = pending.replyHandler;
            pending.replyHandler = nil;
            handler(nil, @"Rust bridge failed");
        }
        return;
    }

    [self.pendingLock lock];
    if (self.stdinClosed) {
        [self.pendingLock unlock];
        if (pending.replyHandler) {
            void (^handler)(id, NSString *) = pending.replyHandler;
            pending.replyHandler = nil;
            handler(nil, @"Rust bridge failed");
        }
        return;
    }
    self.nextRequestId++;
    NSNumber *reqId = @(self.nextRequestId);
    self.pendingAsync[reqId] = pending;
    [self enqueueRequestData:reqData withId:reqId onFailure:^{
        [self failAsyncPendingWithId:reqId];
    }];
    [self.pendingLock unlock];
}

- (void)sendAsyncRequestWithSource:(NSString *)source
                           childId:(NSNumber *)childId
                          bodyJSON:(NSData *)bodyJSON
                           pending:(PendingWebReply *)pending {
    if (!source.length || !bodyJSON.length) {
        if (pending.replyHandler) {
            void (^handler)(id, NSString *) = pending.replyHandler;
            pending.replyHandler = nil;
            handler(nil, @"Rust bridge failed");
        }
        return;
    }

    [self.pendingLock lock];
    if (self.stdinClosed) {
        [self.pendingLock unlock];
        if (pending.replyHandler) {
            void (^handler)(id, NSString *) = pending.replyHandler;
            pending.replyHandler = nil;
            handler(nil, @"Rust bridge failed");
        }
        return;
    }
    self.nextRequestId++;
    NSNumber *reqId = @(self.nextRequestId);
    self.pendingAsync[reqId] = pending;

    NSString *prefixStr = childId
        ? [NSString stringWithFormat:@"{\"source\":\"%@\",\"requestId\":%llu,\"request\":{\"id\":%llu,\"body\":",
            source, reqId.unsignedLongLongValue, childId.unsignedLongLongValue]
        : [NSString stringWithFormat:@"{\"source\":\"%@\",\"requestId\":%llu,\"request\":",
            source, reqId.unsignedLongLongValue];
    NSData *prefixData = [prefixStr dataUsingEncoding:NSUTF8StringEncoding];
    NSData *suffixData = childId
        ? [NSData dataWithBytes:"}}\n" length:3]
        : [NSData dataWithBytes:"}\n" length:2];
    dispatch_async(self.stdoutQueue, ^{
        if (![self writeRawPrefix:prefixData body:bodyJSON bodyOffset:0 suffix:suffixData]) {
            [self failAsyncPendingWithId:reqId];
        }
    });
    [self.pendingLock unlock];
}

- (void)deliverBackgroundEvents:(NSArray *)events target:(NSString *)target targetId:(NSNumber *)targetId {
    WKWebView *view = nil;
    if ([target isEqualToString:@"main"]) {
        view = !self.shellClosed ? self.webView : nil;
    } else if ([target isEqualToString:@"reader"]) {
        if (!targetId || targetId.unsignedLongLongValue == self.readerId) {
            view = self.readerView;
        }
    } else if ([target isEqualToString:@"compose"] && targetId) {
        view = self.composeWindows[targetId].view;
    } else if ([target isEqualToString:@"translate"] && targetId) {
        view = (WKWebView *)self.translateWindows[targetId].contentView;
    }
    if (!view || ![self entryForView:view]) return;
    [view callAsyncJavaScript:@"window.__morrowDeliverEvents(data)"
        arguments:@{@"data": events} inFrame:nil
        inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
}

- (void)setupUserNotifications {
    BOOL hasBundle = [NSBundle.mainBundle.bundlePath.pathExtension isEqualToString:@"app"]
        && NSBundle.mainBundle.bundleIdentifier.length > 0;
    BOOL supported = NO;
    if (hasBundle && !self.smoke.length) {
        if (!self.unFramework) {
            self.unFramework = dlopen("/System/Library/Frameworks/UserNotifications.framework/UserNotifications", RTLD_LAZY);
        }
        Class centerClass = NSClassFromString(@"UNUserNotificationCenter");
        if (centerClass && [centerClass respondsToSelector:@selector(currentNotificationCenter)]) {
            id<MorrowUNCenter> center = [(id)centerClass currentNotificationCenter];
            if (center) {
                center.delegate = self;
                supported = YES;
            }
        }
    }
    self.notificationsSupported = supported;
    if (self.liveMode && !self.smoke.length) {
        [self rustReply:@{
            @"source": @"notificationSupport",
            @"request": @{@"supported": @(supported)}
        }];
    }
}

- (void)reportNotificationDeliveryOk:(BOOL)ok unsupported:(BOOL)unsupported {
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
        [self rustReply:@{
            @"source": @"notificationDeliveryResult",
            @"request": @{
                @"ok": @(ok),
                @"unsupported": @(unsupported)
            }
        }];
    });
}

- (void)showNativeNotificationWithId:(NSString *)notifId title:(NSString *)title body:(NSString *)body {
    if (!self.notificationsSupported || self.smoke.length) {
        [self reportNotificationDeliveryOk:NO unsupported:YES];
        return;
    }
    Class centerClass = NSClassFromString(@"UNUserNotificationCenter");
    Class contentClass = NSClassFromString(@"UNMutableNotificationContent");
    Class requestClass = NSClassFromString(@"UNNotificationRequest");
    if (!centerClass || !contentClass || !requestClass) {
        [self reportNotificationDeliveryOk:NO unsupported:YES];
        return;
    }
    id<MorrowUNCenter> center = [(id)centerClass currentNotificationCenter];
    if (!center) {
        [self reportNotificationDeliveryOk:NO unsupported:YES];
        return;
    }
    __weak MorrowWebView *weakSelf = self;
    NSUInteger authOptions = (1U << 2) | (1U << 1); // Alert | Sound
    [center requestAuthorizationWithOptions:authOptions completionHandler:^(BOOL granted, NSError *authError) {
        if (!granted || authError) {
            [weakSelf reportNotificationDeliveryOk:NO unsupported:NO];
            return;
        }
        id<MorrowUNMutableContent> content = [contentClass new];
        content.title = title;
        content.body = body ?: @"";
        Class soundClass = NSClassFromString(@"UNNotificationSound");
        if (soundClass && [soundClass respondsToSelector:@selector(defaultSound)]) {
            content.sound = [(id)soundClass defaultSound];
        }
        id<MorrowUNRequest> request = [(id)requestClass requestWithIdentifier:notifId content:content trigger:nil];
        if (!request) {
            [weakSelf reportNotificationDeliveryOk:NO unsupported:NO];
            return;
        }
        [center addNotificationRequest:request withCompletionHandler:^(NSError *addError) {
            [weakSelf reportNotificationDeliveryOk:(addError == nil) unsupported:NO];
        }];
    }];
}

- (void)userNotificationCenter:(__unused id)center
       willPresentNotification:(__unused id<MorrowUNNotification>)notification
         withCompletionHandler:(void (^)(NSUInteger options))completionHandler {
    if (completionHandler) {
        completionHandler((1U << 4) | (1U << 3)); // Banner | List
    }
}

- (void)userNotificationCenter:(__unused id)center
didReceiveNotificationResponse:(id<MorrowUNNotificationResponse>)response
         withCompletionHandler:(void (^)(void))completionHandler {
    NSString *notifId = response.notification.request.identifier;
    if (notifId.length) {
        dispatch_async(dispatch_get_main_queue(), ^{
            [self bringMainWindowForward];
        });
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
            [self rustReply:@{
                @"source": @"notificationClicked",
                @"request": @{@"id": notifId}
            }];
        });
    }
    if (completionHandler) completionHandler();
}

- (NSString *)ensureSmokeScratchDir {
    if (self.smokeScratchDir.length && isSafeRegularDir(self.smokeScratchDir)) {
        return self.smokeScratchDir;
    }
    NSString *tmpl = [NSTemporaryDirectory() stringByAppendingPathComponent:@"morrow-mac-smoke-XXXXXX"];
    char buf[PATH_MAX];
    if (![tmpl getFileSystemRepresentation:buf maxLength:sizeof(buf)]) return nil;
    if (!mkdtemp(buf)) return nil;
    // Foundation may reintroduce /var; batch exports require a link-free path.
    char resolved[PATH_MAX];
    if (!realpath(buf, resolved)) {
        rmdir(buf);
        return nil;
    }
    self.smokeScratchDir = [NSFileManager.defaultManager stringWithFileSystemRepresentation:resolved length:strlen(resolved)];
    return self.smokeScratchDir;
}

- (id)resolveAttachmentShellReply:(id)rawValue channel:(NSString *)channel revealToken:(NSString *)revealToken {
    if (![rawValue isKindOfClass:NSDictionary.class] || ![rawValue[@"success"] isEqual:@YES]) {
        return rawValue;
    }
    NSDictionary *dataDict = [rawValue[@"data"] isKindOfClass:NSDictionary.class] ? rawValue[@"data"] : nil;
    BOOL eml = [channel isEqualToString:@"mail:exportLocalMessage"];
    BOOL revealEml = eml && [dataDict[@"revealed"] isEqual:@YES];
    NSMutableDictionary *paths = eml ? self.emlLocationPaths : self.savedLocationPaths;
    NSMutableArray *order = eml ? self.emlLocationOrder : self.savedLocationOrder;
    if ([channel isEqualToString:@"mail:downloadAttachment"] || (eml && !revealEml)) {
        if (dataDict) {
            NSDictionary *savedLoc = [dataDict[@"savedLocation"] isKindOfClass:NSDictionary.class] ? dataDict[@"savedLocation"] : nil;
            NSString *token = [savedLoc[@"token"] isKindOfClass:NSString.class] ? savedLoc[@"token"] : nil;
            NSString *savedPath = [dataDict[@"path"] isKindOfClass:NSString.class] ? dataDict[@"path"] : nil;
            if (token.length && savedPath.length) {
                if (paths[token]) {
                    [order removeObject:token];
                } else if (order.count >= 32) {
                    NSString *oldest = order.firstObject;
                    if (oldest) {
                        [order removeObjectAtIndex:0];
                        [paths removeObjectForKey:oldest];
                    }
                }
                [order addObject:token];
                paths[token] = savedPath;
            }
        }
        return rawValue;
    }
    if ([channel isEqualToString:@"mail:revealSavedAttachment"] || revealEml) {
        BOOL revealed = NO;
        NSString *savedPath = (dataDict && [dataDict[@"revealed"] isEqual:@YES] && revealToken.length)
            ? paths[revealToken]
            : nil;
        if (isSafeRegularSingleLinkFile(savedPath)) {
            if (self.smoke.length) {
                if (self.smokeFailNextShellAction) {
                    self.smokeFailNextShellAction = NO;
                } else {
                    self.smokeLastShellAction = @{
                        @"channel": channel,
                        @"kind": @"selectInFolder",
                        @"path": savedPath,
                        @"downgradedToSelect": @YES,
                    };
                    revealed = YES;
                }
            } else {
                revealed = [NSWorkspace.sharedWorkspace selectFile:savedPath inFileViewerRootedAtPath:@""];
            }
        }
        if (!revealed) {
            return invalidEnvelopeReply(@"This save location is no longer available. The file may have moved or changed.");
        }
        return rawValue;
    }
    if ([channel isEqualToString:@"mail:openAttachmentExternally"]) {
        BOOL opened = NO;
        NSString *openPath = (dataDict && [dataDict[@"path"] isKindOfClass:NSString.class]) ? dataDict[@"path"] : nil;
        if (isSafeRegularSingleLinkFile(openPath)) {
            BOOL downgraded = isDangerousExternalExtension(openPath);
            if (self.smoke.length) {
                if (self.smokeFailNextShellAction) {
                    self.smokeFailNextShellAction = NO;
                } else {
                    self.smokeLastShellAction = @{
                        @"channel": @"mail:openAttachmentExternally",
                        @"kind": downgraded ? @"selectInFolder" : @"launchFile",
                        @"path": openPath,
                        @"downgradedToSelect": @(downgraded),
                    };
                    opened = YES;
                }
            } else if (downgraded) {
                opened = [NSWorkspace.sharedWorkspace selectFile:openPath inFileViewerRootedAtPath:@""];
            } else {
                opened = [NSWorkspace.sharedWorkspace openURL:[NSURL fileURLWithPath:openPath]];
            }
        }
        if (!opened) {
            return invalidEnvelopeReply(@"That attachment could not be opened.");
        }
        return rawValue;
    }
    return rawValue;
}

- (void)completeAsyncReplyForRequestId:(NSNumber *)reqId result:(NSDictionary *)result {
    [self.pendingLock lock];
    PendingWebReply *pending = self.pendingAsync[reqId];
    if (pending) [self.pendingAsync removeObjectForKey:reqId];
    [self.pendingLock unlock];
    if (!pending || !pending.replyHandler) return;

    void (^reply)(id, NSString *) = pending.replyHandler;
    pending.replyHandler = nil;

    WKWebView *view = pending.webView;
    BOOL stillValid = view != nil && [self entryForView:view] != nil;
    if (pending.composeID && self.composeWindows[pending.composeID].view != view) stillValid = NO;
    if (pending.translateID && self.translateWindows[pending.translateID].contentView != view) stillValid = NO;
    if (pending.reader && view != self.readerView) stillValid = NO;
    if (pending.pdf && view != self.pdfView) stillValid = NO;
    if (!pending.composeID && !pending.translateID && !pending.reader && !pending.pdf
        && (view != self.webView || self.shellClosed)) {
        stillValid = NO;
    }
    if (!stillValid) {
        reply(nil, @"Window closed");
        return;
    }
    if (!result) {
        reply(nil, @"Rust bridge failed");
        return;
    }
    if (pending.pdf && result[@"pdfAction"]) {
        [self handlePdf:result[@"pdfAction"] reply:reply];
        return;
    }
    if (!result[@"value"] && !result[@"error"]) {
        reply(nil, @"Rust bridge failed");
        return;
    }
    if ([result[@"openReader"] boolValue]) {
        NSDictionary *target = [result[@"readerTarget"] isKindOfClass:NSDictionary.class] ? result[@"readerTarget"] : nil;
        if (target) {
            self.liveReaderAccountId = [target[@"accountId"] isKindOfClass:NSString.class] ? target[@"accountId"] : nil;
            self.liveReaderMessageId = [target[@"messageId"] isKindOfClass:NSString.class] ? target[@"messageId"] : nil;
            self.lastReaderKeepUnread = [target[@"keepUnread"] boolValue];
        } else {
            self.liveReaderAccountId = nil;
            self.liveReaderMessageId = nil;
            self.lastReaderKeepUnread = NO;
        }
        [self openReader];
    }
    if (result[@"openCompose"]) [self openCompose:result[@"openCompose"]];
    if (result[@"composeTitle"] && pending.composeID) {
        self.composeWindows[pending.composeID].window.title = result[@"composeTitle"];
    }
    if (result[@"openTranslate"]) [self openTranslate:result[@"openTranslate"]];
    NSString *clipboardText = [result[@"clipboardText"] isKindOfClass:NSString.class] ? result[@"clipboardText"] : nil;
    if (clipboardText.length && !self.smoke.length) {
        NSPasteboard *pasteboard = [NSPasteboard generalPasteboard];
        [pasteboard clearContents];
        [pasteboard setString:clipboardText forType:NSPasteboardTypeString];
    }
    id replyValue = [self resolveAttachmentShellReply:result[@"value"]
                                              channel:pending.channel
                                          revealToken:pending.revealToken];
    if (!result[@"error"]) {
        [self syncThemeFromChannel:pending.channel replyValue:replyValue fallbackCandidate:pending.themeCandidate];
    }
    reply(replyValue, result[@"error"]);
    BOOL deliveredViaBus = [result[@"events"] isKindOfClass:NSArray.class];
    if (deliveredViaBus) {
        [view callAsyncJavaScript:@"window.__morrowDeliverEvents(data)"
            arguments:@{@"data": result[@"events"]} inFrame:nil
            inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
    }
    NSDictionary *update = result[@"translateUpdate"];
    if (update) {
        WKWebView *target = (WKWebView *)self.translateWindows[update[@"id"]].contentView;
        [target callAsyncJavaScript:@"window.__morrowFixtureTranslateUpdate(data)"
            arguments:@{@"data": update[@"snapshot"]} inFrame:nil
            inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
    }
    if (!deliveredViaBus && result[@"mailTranslateEvent"]) {
        WKWebView *target = pending.reader && self.readerView ? self.readerView : self.webView;
        [target callAsyncJavaScript:@"window.__morrowLiveTranslateEvent(data)"
            arguments:@{@"data": result[@"mailTranslateEvent"]} inFrame:nil
            inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
    }
    if (!deliveredViaBus && result[@"aiDraftWriteEvent"]) {
        WKWebView *target = pending.composeID ? self.composeWindows[pending.composeID].view : self.webView;
        [target callAsyncJavaScript:@"window.__morrowLiveDraftWriteEvent(data)"
            arguments:@{@"data": result[@"aiDraftWriteEvent"]} inFrame:nil
            inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
    }
    if (!deliveredViaBus && result[@"updateState"]) {
        [self.webView callAsyncJavaScript:@"window.__morrowLiveUpdateState(data)"
            arguments:@{@"data": result[@"updateState"]} inFrame:nil
            inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
    }
    if (!deliveredViaBus && result[@"updatePrepareForInstall"]) {
        [self.webView callAsyncJavaScript:@"window.__morrowLiveUpdatePrepareForInstall(data)"
            arguments:@{@"data": result[@"updatePrepareForInstall"]} inFrame:nil
            inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
    }
    if (!deliveredViaBus && result[@"updateResume"]) {
        [self.webView callAsyncJavaScript:@"window.__morrowLiveUpdateResume(data)"
            arguments:@{@"data": result[@"updateResume"]} inFrame:nil
            inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
    }
    if (!deliveredViaBus && result[@"readerOpenFailed"]) {
        [self.webView callAsyncJavaScript:@"window.__morrowLiveReaderOpenFailed(data)"
            arguments:@{@"data": result[@"readerOpenFailed"]} inFrame:nil
            inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
    }
    // Programmatic close bypasses windowShouldClose after the renderer acknowledges.
    if (pending.composeID && [result[@"closeCompose"] isEqual:pending.composeID]) {
        [self.composeWindows[pending.composeID].window close];
    }
    if (!deliveredViaBus && result[@"syncStatus"]) {
        [self.webView callAsyncJavaScript:@"window.__morrowFixtureSyncStatus(data)"
            arguments:@{@"data": result[@"syncStatus"]} inFrame:nil
            inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
    }
}

- (void)stdinReaderLoop {
    for (;;) {
        @autoreleasepool {
            char *line = NULL;
            size_t capacity = 0;
            ssize_t length = getline(&line, &capacity, stdin);
            NSData *bytes = length > 0 ? [NSData dataWithBytes:line length:(NSUInteger)length] : nil;
            free(line);
            if (!bytes) break;
            id parsed = [NSJSONSerialization JSONObjectWithData:bytes options:0 error:nil];
            if (![parsed isKindOfClass:NSDictionary.class]) continue;
            NSDictionary *dict = (NSDictionary *)parsed;
            if ([dict[@"hostAction"] isEqualToString:@"openExternalUrl"]) {
                NSString *rawUrl = [dict[@"url"] isKindOfClass:NSString.class] ? dict[@"url"] : nil;
                if (rawUrl.length && !self.smoke.length) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        [self openExternalBrowserURLString:rawUrl];
                    });
                }
                continue;
            }
            if ([dict[@"hostAction"] isEqualToString:@"activateApp"]) {
                NSArray *rawUrls = [dict[@"urls"] isKindOfClass:NSArray.class] ? dict[@"urls"] : @[];
                NSMutableArray<NSURL *> *parsedUrls = [NSMutableArray new];
                for (id item in rawUrls) {
                    if (![item isKindOfClass:NSString.class] || [item length] > 2048) continue;
                    NSURL *url = [NSURL URLWithString:(NSString *)item];
                    if (url && [url.scheme.lowercaseString isEqualToString:@"morrow-message"]) {
                        [parsedUrls addObject:url];
                    }
                }
                dispatch_async(dispatch_get_main_queue(), ^{
                    [self bringMainWindowForward];
                    if (parsedUrls.count) {
                        [self application:NSApp openURLs:parsedUrls];
                    }
                });
                continue;
            }
            if ([dict[@"hostAction"] isEqualToString:@"terminateNow"]) {
                dispatch_async(dispatch_get_main_queue(), ^{
                    [NSApp terminate:nil];
                });
                continue;
            }
            if ([dict[@"hostAction"] isEqualToString:@"arrangeReaderPair"]) {
                dispatch_async(dispatch_get_main_queue(), ^{
                    [self arrangeReaderPairWindows];
                });
                continue;
            }
            if ([dict[@"hostAction"] isEqualToString:@"showNotification"]) {
                NSString *notifId = [dict[@"id"] isKindOfClass:NSString.class] ? dict[@"id"] : nil;
                NSString *title = [dict[@"title"] isKindOfClass:NSString.class] ? dict[@"title"] : nil;
                NSString *body = [dict[@"body"] isKindOfClass:NSString.class] ? dict[@"body"] : @"";
                if (notifId.length && title.length && !self.smoke.length) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        [self showNativeNotificationWithId:notifId title:title body:body];
                    });
                }
                continue;
            }
            if ([dict[@"hostAction"] isEqualToString:@"deliverEvents"]) {
                NSString *target = [dict[@"windowTarget"] isKindOfClass:NSString.class] ? dict[@"windowTarget"] : nil;
                NSNumber *targetId = [dict[@"windowId"] isKindOfClass:NSNumber.class] ? dict[@"windowId"] : nil;
                NSArray *events = [dict[@"events"] isKindOfClass:NSArray.class] ? dict[@"events"] : nil;
                if (events.count) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        [self deliverBackgroundEvents:events target:target targetId:targetId];
                    });
                }
                continue;
            }
            NSNumber *reqId = [dict[@"requestId"] isKindOfClass:NSNumber.class] ? dict[@"requestId"] : nil;
            if (!reqId) continue;
            [self.pendingLock lock];
            SyncRustWaiter *waiter = self.syncWaiters[reqId];
            if (waiter) [self.syncWaiters removeObjectForKey:reqId];
            [self.pendingLock unlock];
            if (waiter) {
                [waiter completeWithResult:dict];
            } else {
                dispatch_async(dispatch_get_main_queue(), ^{
                    [self completeAsyncReplyForRequestId:reqId result:dict];
                });
            }
        }
    }
    [self.pendingLock lock];
    self.stdinClosed = YES;
    NSArray<SyncRustWaiter *> *danglingSync = self.syncWaiters.allValues;
    [self.syncWaiters removeAllObjects];
    NSArray<NSNumber *> *danglingAsyncKeys = self.pendingAsync.allKeys;
    [self.pendingLock unlock];
    for (SyncRustWaiter *waiter in danglingSync) {
        [waiter completeWithResult:nil];
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        for (NSNumber *reqId in danglingAsyncKeys) {
            [self completeAsyncReplyForRequestId:reqId result:nil];
        }
        if (!self.shellClosed || self.composeWindows.count || self.translateWindows.count) {
            self.status = 1;
        }
        [self stop];
    });
}

- (void)startStdinReaderThread {
    [NSThread detachNewThreadSelector:@selector(stdinReaderLoop) toTarget:self withObject:nil];
}

- (void)userContentController:(__unused WKUserContentController *)controller
      didReceiveScriptMessage:(WKScriptMessage *)message {
    if (![message.name isEqualToString:@"morrowTitlebar"]) return;
    if (message.webView != self.webView || ![message.webView isKindOfClass:MorrowInsetTitlebarWebView.class]) return;
    if (![self isTrustedUIWebView:message.webView frame:message.frameInfo]) return;
    if (!self.window || self.shellClosed) return;
    if (self.mainInFullScreen || (self.window.styleMask & NSWindowStyleMaskFullScreen) != 0) return;
    if (![message.body isKindOfClass:NSDictionary.class]) return;
    NSString *action = [message.body[@"action"] isKindOfClass:NSString.class]
        ? (NSString *)message.body[@"action"] : nil;
    if ([action isEqualToString:@"drag"]) {
        MorrowInsetTitlebarWebView *insetView = (MorrowInsetTitlebarWebView *)message.webView;
        NSEvent *event = [insetView takeRecentLeftMouseDownEventWithMaxAge:0.75];
        if (!event) return;
        if (self.smoke.length) {
            self.smokeTitlebarDragCount++;
            self.smokeLastTitlebarAction = @"drag";
            return;
        }
        [self.window performWindowDragWithEvent:event];
        return;
    }
    if ([action isEqualToString:@"zoom"]) {
        if (self.smoke.length) {
            self.smokeTitlebarZoomCount++;
            self.smokeLastTitlebarAction = @"zoom";
            return;
        }
        [self.window performZoom:nil];
        return;
    }
}

- (void)userContentController:(__unused WKUserContentController *)controller
    didReceiveScriptMessage:(WKScriptMessage *)message replyHandler:(void (^)(id, NSString *))reply {
    NSURL *entry = [self entryForView:message.webView];
    if (!entry || !message.frameInfo.mainFrame || ![message.frameInfo.request.URL isEqual:entry]
        || ![message.webView.URL isEqual:entry]) {
        reply(nil, @"Unsupported channel");
        return;
    }
    if (![message.body isKindOfClass:NSDictionary.class]
        || ![NSJSONSerialization isValidJSONObject:message.body]) {
        reply(nil, @"Invalid bridge request");
        return;
    }
    NSData *data = [NSJSONSerialization dataWithJSONObject:message.body options:0 error:nil];
    id channel = message.body[@"channel"];
    if (!data || data.length > 38000000) {
        reply(nil, @"Invalid bridge request");
        return;
    }
    BOOL reader = message.webView == self.readerView;
    BOOL pdf = message.webView == self.pdfView;
    NSNumber *identifier = [self composeIDForWindow:message.webView.window];
    NSNumber *translateID = [self translateIDForWindow:message.webView.window];
    BOOL main = message.webView == self.webView;
    BOOL invoke = [message.body[@"operation"] isEqual:@"invoke"];
    if (pdf && invoke && self.smoke.length && [channel isEqual:@"pdf:smokeReady"]) {
        self.firstPdfPageChecked = YES;
        reply(@YES, nil);
        return;
    }
    if ((main || reader) && invoke && self.smoke.length && [channel isEqual:@"reader:smokeStatus"]) {
        reply(@(self.smokeReadersClosed), nil);
        return;
    }
    if ((main || reader) && invoke && self.liveSmoke && [channel isEqual:@"live:smokeWindowAction"]) {
        id payload = message.body[@"payload"];
        NSString *action = [payload isKindOfClass:NSDictionary.class] ? payload[@"action"] : nil;
        if ([action isEqual:@"readClipboard"]) {
            NSDictionary *clip = [self rustReply:@{@"source": @"smokeClipboard"}];
            reply(clip[@"value"] ?: NSNull.null, nil);
            return;
        }
        if ([action isEqual:@"readExternalUrls"]) {
            NSDictionary *urls = [self rustReply:@{@"source": @"smokeExternalUrls"}];
            reply(urls[@"value"] ?: @[], nil);
            return;
        }
        if ([action isEqual:@"secretsService"]) {
            NSDictionary *svc = [self rustReply:@{@"source": @"smokeSecretsService"}];
            reply(svc[@"value"] ?: NSNull.null, nil);
            return;
        }
        if (main && [action isEqual:@"saveMainBounds"]) {
            if ([payload[@"width"] isKindOfClass:NSNumber.class] && [payload[@"height"] isKindOfClass:NSNumber.class]) {
                [self.window setContentSize:NSMakeSize([payload[@"width"] doubleValue], [payload[@"height"] doubleValue])];
            }
            [self saveWindowState:self.window kind:@"main"];
            NSDictionary *placed = [self rustReply:@{@"source": @"placeWindow", @"request": @{
                @"kind": @"main", @"width": @(1160), @"height": @(760), @"displays": @[]
            }}];
            reply(placed[@"value"] ?: NSNull.null, nil);
            return;
        }
        if ((main || reader) && [action isEqual:@"saveReaderBounds"] && self.readerWindow) {
            if ([payload[@"width"] isKindOfClass:NSNumber.class] && [payload[@"height"] isKindOfClass:NSNumber.class]) {
                [self.readerWindow setContentSize:NSMakeSize([payload[@"width"] doubleValue], [payload[@"height"] doubleValue])];
            }
            [self saveWindowState:self.readerWindow kind:@"reader"];
            reply(@YES, nil);
            return;
        }
        if ((main || reader) && [action isEqual:@"windowFrames"]) {
            NSMutableArray *composeFrames = [NSMutableArray new];
            for (NSNumber *cid in self.composeWindows) {
                NSWindow *w = self.composeWindows[cid].window;
                if (!w) continue;
                NSRect f = w.frame;
                [composeFrames addObject:@{
                    @"id": cid, @"x": @(f.origin.x), @"y": @(f.origin.y),
                    @"width": @(f.size.width), @"height": @(f.size.height)
                }];
            }
            NSMutableArray *translateFrames = [NSMutableArray new];
            for (NSNumber *tid in self.translateWindows) {
                NSWindow *w = self.translateWindows[tid];
                if (!w) continue;
                NSRect f = w.frame;
                [translateFrames addObject:@{
                    @"id": tid, @"x": @(f.origin.x), @"y": @(f.origin.y),
                    @"width": @(f.size.width), @"height": @(f.size.height)
                }];
            }
            id mainFrame = NSNull.null;
            if (self.window) {
                NSRect f = self.window.frame;
                mainFrame = @{@"x": @(f.origin.x), @"y": @(f.origin.y), @"width": @(f.size.width), @"height": @(f.size.height)};
            }
            id readerFrame = NSNull.null;
            if (self.readerWindow) {
                NSRect f = self.readerWindow.frame;
                readerFrame = @{@"x": @(f.origin.x), @"y": @(f.origin.y), @"width": @(f.size.width), @"height": @(f.size.height)};
            }
            reply(@{
                @"main": mainFrame,
                @"reader": readerFrame,
                @"compose": composeFrames,
                @"translate": translateFrames,
            }, nil);
            return;
        }
        if (main && [action isEqual:@"printCount"]) {
            reply(@(self.smokePrintCount), nil);
            return;
        }
        if (main && [action isEqual:@"previewReceiptPdf"]) {
            self.liveReaderAccountId = payload[@"accountId"];
            self.liveReaderMessageId = payload[@"emailId"];
            [self previewReaderPdf:nil];
            reply(@YES, nil);
            return;
        }
        if (main && [action isEqual:@"resizeMainBounds"]) {
            if ([payload[@"width"] isKindOfClass:NSNumber.class] && [payload[@"height"] isKindOfClass:NSNumber.class]) {
                [self.window setContentSize:NSMakeSize([payload[@"width"] doubleValue], [payload[@"height"] doubleValue])];
            }
            reply(@YES, nil);
            return;
        }
        if (main && [action isEqual:@"triggerTerminate"]) {
            if (!self.composeWindows.count && ![payload[@"allowWithoutCompose"] isEqual:@YES]) {
                reply(@{@"error": @"triggerTerminate requires an open Compose window during smoke"}, nil);
                return;
            }
            [NSApp terminate:nil];
            reply(@{
                @"terminated": self.shellClosed ? @YES : @NO,
                @"shellClosed": self.shellClosed ? @YES : @NO,
                @"composeCount": @(self.composeWindows.count),
            }, nil);
            return;
        }
        if (main && [action isEqual:@"queueConfirm"]) {
            if ([payload[@"result"] isKindOfClass:NSNumber.class]) {
                [self.smokeConfirmQueue addObject:payload[@"result"]];
            }
            reply(@YES, nil);
            return;
        }
        if (main && [action isEqual:@"lastConfirmMessage"]) {
            reply(self.smokeLastConfirmMessage ?: NSNull.null, nil);
            return;
        }
        if (main && [action isEqual:@"queueOpenPanel"]) {
            if ([payload[@"cancelled"] isEqual:@YES]) {
                [self.smokeOpenPanelQueue addObject:NSNull.null];
            } else if ([payload[@"sampleReadme"] isEqual:@YES]) {
                NSString *readmePath = [self.root stringByAppendingPathComponent:@"README.md"];
                [self.smokeOpenPanelQueue addObject:@[readmePath]];
            } else if ([payload[@"paths"] isKindOfClass:NSArray.class]) {
                [self.smokeOpenPanelQueue addObject:payload[@"paths"]];
            }
            reply(@YES, nil);
            return;
        }
        if (main && [action isEqual:@"queueNativePanel"]) {
            if ([payload isKindOfClass:NSDictionary.class]) {
                NSMutableDictionary *entry = [payload mutableCopy];
                NSString *scratchName = [payload[@"scratchFilename"] isKindOfClass:NSString.class] ? payload[@"scratchFilename"] : nil;
                if (scratchName.length) {
                    NSString *scratchDir = [self ensureSmokeScratchDir];
                    NSString *safeName = sanitizePanelFilename(scratchName, @"smoke-file.bin");
                    if (scratchDir.length) {
                        entry[@"path"] = [scratchDir stringByAppendingPathComponent:safeName];
                    }
                }
                [self.smokeNativePanelQueue addObject:entry];
            }
            reply(@YES, nil);
            return;
        }
        if (reader && [action isEqual:@"smokeScratchPath"]) {
            NSString *rawName = [payload[@"filename"] isKindOfClass:NSString.class] ? payload[@"filename"] : @"";
            NSString *safeName = sanitizePanelFilename(rawName, @"");
            if (!safeName.length || ![safeName isEqualToString:rawName]) {
                reply(NSNull.null, nil);
                return;
            }
            NSString *scratchDir = [self ensureSmokeScratchDir];
            reply(scratchDir.length ? [scratchDir stringByAppendingPathComponent:safeName] : NSNull.null, nil);
            return;
        }
        if (main && [action isEqual:@"writeSmokeScratchFile"]) {
            NSString *rawName = [payload[@"filename"] isKindOfClass:NSString.class] ? payload[@"filename"] : @"";
            NSString *safeName = sanitizePanelFilename(rawName, @"");
            NSString *content = [payload[@"content"] isKindOfClass:NSString.class] ? payload[@"content"] : nil;
            if (!safeName.length || ![safeName isEqualToString:rawName] || !content) {
                reply(@{@"ok": @NO, @"error": @"Invalid scratch write"}, nil);
                return;
            }
            NSString *scratchDir = [self ensureSmokeScratchDir];
            NSString *target = scratchDir.length ? [scratchDir stringByAppendingPathComponent:safeName] : nil;
            if (!target.length) {
                reply(@{@"ok": @NO, @"error": @"Missing scratch dir"}, nil);
                return;
            }
            NSData *bytes = [content dataUsingEncoding:NSUTF8StringEncoding];
            NSError *writeErr = nil;
            if (!bytes || ![bytes writeToFile:target options:NSDataWritingAtomic error:&writeErr]) {
                reply(@{@"ok": @NO, @"error": writeErr.localizedDescription ?: @"Scratch write failed"}, nil);
                return;
            }
            reply(@{@"ok": @YES, @"path": target}, nil);
            return;
        }
        if (main && [action isEqual:@"readSmokeScratchFile"]) {
            NSString *rawName = [payload[@"filename"] isKindOfClass:NSString.class] ? payload[@"filename"] : @"";
            NSString *safeName = sanitizePanelFilename(rawName, @"");
            if (!safeName.length || ![safeName isEqualToString:rawName]) {
                reply(@{@"ok": @NO, @"error": @"Invalid scratch filename"}, nil);
                return;
            }
            NSString *scratchDir = [self ensureSmokeScratchDir];
            NSString *target = scratchDir.length ? [scratchDir stringByAppendingPathComponent:safeName] : nil;
            if (!target.length || ![NSFileManager.defaultManager fileExistsAtPath:target]) {
                reply(@{@"ok": @YES, @"exists": @NO}, nil);
                return;
            }
            if (!isSafeRegularSingleLinkFile(target)) {
                reply(@{@"ok": @NO, @"error": @"Unsafe scratch target"}, nil);
                return;
            }
            NSData *bytes = [NSData dataWithContentsOfFile:target];
            NSString *text = bytes ? [[NSString alloc] initWithData:bytes encoding:NSUTF8StringEncoding] : nil;
            reply(@{
                @"ok": @YES,
                @"exists": @YES,
                @"content": text ?: NSNull.null,
                @"size": @(bytes ? bytes.length : 0)
            }, nil);
            return;
        }
        if (main && [action isEqual:@"lastShellAction"]) {
            id lastAction = self.smokeLastShellAction;
            self.smokeLastShellAction = nil;
            reply(lastAction ?: NSNull.null, nil);
            return;
        }
        if (main && [action isEqual:@"failNextShellAction"]) {
            self.smokeFailNextShellAction = YES;
            reply(@YES, nil);
            return;
        }
        if (main && [action isEqual:@"testSheetCloseGuard"]) {
            if (self.readerWindow || self.pdfWindow) {
                reply(@{@"ok": @NO, @"error": @"Unexpected open Reader or PDF window"}, nil);
                return;
            }
            NSWindow *testReader = [[NSWindow alloc] initWithContentRect:NSMakeRect(40, 40, 300, 200)
                                                               styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable
                                                                 backing:NSBackingStoreBuffered defer:NO];
            testReader.releasedWhenClosed = NO;
            testReader.delegate = self;
            NSWindow *testPdf = [[NSWindow alloc] initWithContentRect:NSMakeRect(80, 80, 300, 200)
                                                            styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable
                                                              backing:NSBackingStoreBuffered defer:NO];
            testPdf.releasedWhenClosed = NO;
            testPdf.delegate = self;
            NSWindow *testReaderClean = [[NSWindow alloc] initWithContentRect:NSMakeRect(100, 100, 300, 200)
                                                                    styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable
                                                                      backing:NSBackingStoreBuffered defer:NO];
            testReaderClean.releasedWhenClosed = NO;
            testReaderClean.delegate = self;
            NSWindow *sheet1 = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 200, 120)
                                                           styleMask:NSWindowStyleMaskTitled
                                                             backing:NSBackingStoreBuffered defer:NO];
            sheet1.releasedWhenClosed = NO;
            NSWindow *sheet2 = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 200, 120)
                                                           styleMask:NSWindowStyleMaskTitled
                                                             backing:NSBackingStoreBuffered defer:NO];
            sheet2.releasedWhenClosed = NO;
            self.readerWindow = testReader;
            self.pdfWindow = testPdf;
            [testReader beginSheet:sheet1 completionHandler:nil];
            BOOL readerBlockedWithSheet = ![self windowShouldClose:testReader] && testReader.attachedSheet == sheet1;
            [testPdf beginSheet:sheet2 completionHandler:nil];
            BOOL pdfBlockedWithSheet = ![self windowShouldClose:testPdf] && testPdf.attachedSheet == sheet2;
            self.readerWindow = testReaderClean;
            BOOL readerBlockedByPdfSheet = testReaderClean.attachedSheet == nil && ![self windowShouldClose:testReaderClean];
            [testReader endSheet:sheet1 returnCode:NSModalResponseCancel];
            [testPdf endSheet:sheet2 returnCode:NSModalResponseCancel];
            self.readerWindow = testReaderClean;
            self.pdfWindow = nil;
            BOOL readerAllowedWithoutSheet = [self windowShouldClose:testReaderClean];
            self.readerWindow = testPdf;
            self.pdfWindow = testReaderClean;
            BOOL pdfAllowedWithoutSheet = [self windowShouldClose:testReaderClean];
            testReader.delegate = nil;
            testPdf.delegate = nil;
            testReaderClean.delegate = nil;
            self.pdfWindow = nil;
            self.readerWindow = nil;
            [sheet1 orderOut:nil];
            [sheet2 orderOut:nil];
            [testPdf close];
            [testReader close];
            [testReaderClean close];
            reply(@{
                @"ok": (readerBlockedWithSheet && readerAllowedWithoutSheet && pdfBlockedWithSheet && readerBlockedByPdfSheet && pdfAllowedWithoutSheet) ? @YES : @NO,
                @"readerBlockedWithSheet": readerBlockedWithSheet ? @YES : @NO,
                @"readerAllowedWithoutSheet": readerAllowedWithoutSheet ? @YES : @NO,
                @"pdfBlockedWithSheet": pdfBlockedWithSheet ? @YES : @NO,
                @"readerBlockedByPdfSheet": readerBlockedByPdfSheet ? @YES : @NO,
                @"pdfAllowedWithoutSheet": pdfAllowedWithoutSheet ? @YES : @NO,
            }, nil);
            return;
        }
        if (main && [action isEqual:@"verifyExternalBrowserUrlGuard"]) {
            NSURL *googleUrl = [self validatedExternalBrowserURL:@"https://accounts.google.com/o/oauth2/v2/auth?client_id=1&redirect_uri=http%3A%2F%2F127.0.0.1%3A4321%2Fapi%2Foauth%2Fgoogle%2Fcallback"];
            NSURL *ipv6Url = [self validatedExternalBrowserURL:@"https://[2001:db8::1]:8443/auth"];
            NSString *oversized = [@"https://accounts.google.com/" stringByPaddingToLength:4100 withString:@"a" startingAtIndex:0];
            BOOL rejectedAll = YES;
            for (id bad in @[
                @"",
                @"http://accounts.google.com/auth",
                @"http://127.0.0.1:4321/callback",
                @"javascript:alert(1)",
                @"file:///Applications/Google%20Chrome.app",
                @"https://user:pass@accounts.google.com/auth",
                @"https://user@accounts.google.com/auth",
                @"https://accounts.google.com/a b",
                @"https://accounts.google.com/a\nb",
                oversized,
            ]) {
                if ([self validatedExternalBrowserURL:bad] != nil) {
                    rejectedAll = NO;
                }
            }
            reply(@{
                @"ok": (googleUrl != nil && ipv6Url != nil && rejectedAll) ? @YES : @NO,
                @"googleOk": googleUrl != nil ? @YES : @NO,
                @"ipv6Ok": ipv6Url != nil ? @YES : @NO,
                @"rejectedAll": rejectedAll ? @YES : @NO,
            }, nil);
            return;
        }
        if (main && [action isEqual:@"verifyAttachmentShellGuards"]) {
            NSString *scratchDir = [self ensureSmokeScratchDir];
            if (!scratchDir.length) {
                reply(@{@"ok": @NO, @"error": @"Missing scratch dir"}, nil);
                return;
            }
            NSString *safeTxt = [scratchDir stringByAppendingPathComponent:@"guard-notes.txt"];
            [@"hello" writeToFile:safeTxt atomically:YES encoding:NSUTF8StringEncoding error:nil];
            NSString *symFile = [scratchDir stringByAppendingPathComponent:@"guard-sym.txt"];
            [NSFileManager.defaultManager removeItemAtPath:symFile error:nil];
            symlink(safeTxt.fileSystemRepresentation, symFile.fileSystemRepresentation);
            NSString *hardSrc = [scratchDir stringByAppendingPathComponent:@"guard-hard-src.txt"];
            NSString *hardDst = [scratchDir stringByAppendingPathComponent:@"guard-hard-dst.txt"];
            [@"hard" writeToFile:hardSrc atomically:YES encoding:NSUTF8StringEncoding error:nil];
            [NSFileManager.defaultManager removeItemAtPath:hardDst error:nil];
            link(hardSrc.fileSystemRepresentation, hardDst.fileSystemRepresentation);
            NSString *missingPath = [scratchDir stringByAppendingPathComponent:@"guard-missing.txt"];
            [NSFileManager.defaultManager removeItemAtPath:missingPath error:nil];

            BOOL isInvalidErr = YES;
            for (id badOpen in @[
                @{@"success": @YES},
                @{@"success": @YES, @"data": @{}},
                @{@"success": @YES, @"data": @{@"path": missingPath}},
                @{@"success": @YES, @"data": @{@"path": symFile}},
                @{@"success": @YES, @"data": @{@"path": hardDst}},
            ]) {
                id res = [self resolveAttachmentShellReply:badOpen channel:@"mail:openAttachmentExternally" revealToken:nil];
                if (![res isKindOfClass:NSDictionary.class] || ![res[@"success"] isEqual:@NO] || ![res[@"error"][@"code"] isEqual:@"invalid"]) {
                    isInvalidErr = NO;
                }
            }
            id backendErr = @{@"success": @NO, @"error": @{@"code": @"not-found", @"message": @"Missing"}};
            id passthrough = [self resolveAttachmentShellReply:backendErr channel:@"mail:openAttachmentExternally" revealToken:nil];
            if (![passthrough[@"error"][@"code"] isEqual:@"not-found"]) isInvalidErr = NO;

            NSMutableArray *savedOrderBackup = [self.savedLocationOrder mutableCopy];
            NSMutableDictionary *savedPathsBackup = [self.savedLocationPaths mutableCopy];
            [self.savedLocationOrder removeAllObjects];
            [self.savedLocationPaths removeAllObjects];
            for (NSUInteger i = 0; i < 35; i++) {
                NSString *tok = [NSString stringWithFormat:@"guard-tok-%lu", (unsigned long)i];
                NSString *fp = [scratchDir stringByAppendingPathComponent:[NSString stringWithFormat:@"lru-%lu.txt", (unsigned long)i]];
                if (i >= 32 || i == 3) {
                    [@"ok" writeToFile:fp atomically:YES encoding:NSUTF8StringEncoding error:nil];
                }
                [self resolveAttachmentShellReply:@{@"success": @YES, @"data": @{@"savedLocation": @{@"token": tok}, @"path": fp}}
                                          channel:@"mail:downloadAttachment" revealToken:nil];
            }
            id evictedRes = [self resolveAttachmentShellReply:@{@"success": @YES, @"data": @{@"revealed": @YES}}
                                                      channel:@"mail:revealSavedAttachment" revealToken:@"guard-tok-0"];
            id noDataReveal = [self resolveAttachmentShellReply:@{@"success": @YES}
                                                        channel:@"mail:revealSavedAttachment" revealToken:@"guard-tok-34"];
            NSString *deletedFp = self.savedLocationPaths[@"guard-tok-3"];
            [NSFileManager.defaultManager removeItemAtPath:deletedFp error:nil];
            id missingReveal = [self resolveAttachmentShellReply:@{@"success": @YES, @"data": @{@"revealed": @YES}}
                                                         channel:@"mail:revealSavedAttachment" revealToken:@"guard-tok-3"];
            self.savedLocationPaths[@"guard-tok-32"] = symFile;
            id symReveal = [self resolveAttachmentShellReply:@{@"success": @YES, @"data": @{@"revealed": @YES}}
                                                     channel:@"mail:revealSavedAttachment" revealToken:@"guard-tok-32"];
            self.savedLocationPaths[@"guard-tok-33"] = hardDst;
            id hardReveal = [self resolveAttachmentShellReply:@{@"success": @YES, @"data": @{@"revealed": @YES}}
                                                      channel:@"mail:revealSavedAttachment" revealToken:@"guard-tok-33"];
            id okReveal = [self resolveAttachmentShellReply:@{@"success": @YES, @"data": @{@"revealed": @YES}}
                                                    channel:@"mail:revealSavedAttachment" revealToken:@"guard-tok-34"];
            self.smokeLastShellAction = nil;
            self.savedLocationOrder = savedOrderBackup;
            self.savedLocationPaths = savedPathsBackup;

            for (id badRev in @[evictedRes, noDataReveal, missingReveal, symReveal, hardReveal]) {
                if (![badRev isKindOfClass:NSDictionary.class] || ![badRev[@"success"] isEqual:@NO] || ![badRev[@"error"][@"code"] isEqual:@"invalid"]) {
                    isInvalidErr = NO;
                }
            }
            BOOL okRevealPassed = [okReveal isKindOfClass:NSDictionary.class] && [okReveal[@"success"] isEqual:@YES];
            reply(@{
                @"ok": (isInvalidErr && okRevealPassed) ? @YES : @NO,
                @"isInvalidErr": isInvalidErr ? @YES : @NO,
                @"okRevealPassed": okRevealPassed ? @YES : @NO,
            }, nil);
            return;
        }
        if (main && [action isEqual:@"pageZoom"]) {
            WKWebView *targetView = [self activeWebViewForMenu] ?: self.webView;
            reply(@(targetView.pageZoom), nil);
            return;
        }
        if (main && [action isEqual:@"validateMenuAction"]) {
            id rawSel = payload[@"selector"] ?: payload[@"action"];
            NSString *selName = [rawSel isKindOfClass:NSString.class] ? rawSel : @"";
            SEL sel = NSSelectorFromString(selName);
            NSMenuItem *dummy = [[NSMenuItem alloc] initWithTitle:@"" action:sel keyEquivalent:@""];
            reply(@([self validateMenuItem:dummy]), nil);
            return;
        }
        if (main && [action isEqual:@"composeAttachRect"]) {
            NSNumber *cid = [payload[@"composeId"] isKindOfClass:NSNumber.class] ? payload[@"composeId"] : nil;
            ComposeWindow *compose = cid ? self.composeWindows[cid] : nil;
            WKWebView *targetView = compose.view;
            if (!targetView || ![self entryForView:targetView]) {
                reply(@{@"ok": @NO, @"error": @"Missing compose window"}, nil);
                return;
            }
            NSString *script =
                @"(() => {"
                "const btn = document.getElementById('compose-attach');"
                "if (!btn || btn.disabled) return null;"
                "btn.scrollIntoView({ block: 'center', inline: 'center' });"
                "const r = btn.getBoundingClientRect();"
                "const x = r.left + r.width / 2;"
                "const y = r.top + r.height / 2;"
                "const hit = document.elementFromPoint(x, y);"
                "if (!(r.width > 0 && r.height > 0) || !hit || !btn.contains(hit)) return null;"
                "return { x, y };"
                "})()";
            [targetView evaluateJavaScript:script completionHandler:^(id result, NSError *error) {
                if (error || ![result isKindOfClass:NSDictionary.class]) {
                    reply(@{@"ok": @NO, @"error": error.localizedDescription ?: @"Missing attach button"}, nil);
                    return;
                }
                reply(@{@"ok": @YES, @"x": result[@"x"], @"y": result[@"y"]}, nil);
            }];
            return;
        }
        if (main && [action isEqual:@"smokeClickPoint"]) {
            if (![payload[@"x"] isKindOfClass:NSNumber.class] || ![payload[@"y"] isKindOfClass:NSNumber.class]) {
                reply(@NO, nil);
                return;
            }
            NSString *targetKind = [payload[@"target"] isKindOfClass:NSString.class] ? payload[@"target"] : @"main";
            NSWindow *targetWin = self.window;
            WKWebView *targetView = self.webView;
            if ([targetKind isEqual:@"compose"] && [payload[@"composeId"] isKindOfClass:NSNumber.class]) {
                ComposeWindow *compose = self.composeWindows[payload[@"composeId"]];
                targetWin = compose.window;
                targetView = compose.view;
            }
            if (!targetWin || !targetView || ![self entryForView:targetView]) {
                reply(@NO, nil);
                return;
            }
            CGFloat cx = [payload[@"x"] doubleValue];
            CGFloat cy = [payload[@"y"] doubleValue];
            BOOL doubleClick = [payload[@"doubleClick"] boolValue];
            if (!isfinite(cx) || !isfinite(cy)) {
                reply(@NO, nil);
                return;
            }
            if (self.smoke.length) {
                [targetWin makeKeyAndOrderFront:nil];
                [targetWin orderFrontRegardless];
            }
            [targetWin displayIfNeeded];
            CGFloat zoom = targetView.pageZoom > 0 ? targetView.pageZoom : 1.0;
            CGFloat ptX = cx * zoom;
            CGFloat ptY = cy * zoom;
            CGFloat viewX = targetView.bounds.origin.x + ptX;
            CGFloat viewY = targetView.isFlipped
                ? (targetView.bounds.origin.y + ptY)
                : (targetView.bounds.origin.y + targetView.bounds.size.height - ptY);
            NSPoint viewPt = NSMakePoint(viewX, viewY);
            NSPoint winPt = [targetView convertPoint:viewPt toView:nil];
            NSView *superview = targetView.superview ?: targetView;
            NSPoint superPt = [targetView convertPoint:viewPt toView:superview];
            NSView *hitView = [targetView hitTest:superPt] ?: targetView;
            NSString *hitName = NSStringFromClass(hitView.class) ?: @"";
            __weak MorrowWebView *weakSelf = self;
            __weak NSWindow *weakWin = targetWin;
            __weak WKWebView *weakView = targetView;
            __weak NSView *weakHit = hitView;
            dispatch_async(dispatch_get_main_queue(), ^{
                MorrowWebView *strongSelf = weakSelf;
                NSWindow *win = weakWin;
                WKWebView *view = weakView;
                NSView *hit = weakHit;
                if (!strongSelf || !win || !view || !hit || ![strongSelf entryForView:view]) {
                    reply(@{@"ok": @NO, @"error": @"Target window closed before click"}, nil);
                    return;
                }
                if (strongSelf.smoke.length) {
                    [win makeKeyAndOrderFront:nil];
                    [win orderFrontRegardless];
                }
                if (win.firstResponder != hit) {
                    [win makeFirstResponder:hit];
                }
                NSInteger winNum = win.windowNumber;
                NSTimeInterval moveTs = NSProcessInfo.processInfo.systemUptime;
                NSInteger moveNum = ++strongSelf.smokeEventNumber;
                NSEvent *moved = [NSEvent mouseEventWithType:NSEventTypeMouseMoved
                                                    location:winPt
                                               modifierFlags:0
                                                   timestamp:moveTs
                                                windowNumber:winNum
                                                     context:nil
                                                 eventNumber:moveNum
                                                  clickCount:0
                                                    pressure:0.0];
                [hit mouseMoved:moved];
                dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 15 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
                    MorrowWebView *s2 = weakSelf;
                    NSWindow *w2 = weakWin;
                    WKWebView *v2 = weakView;
                    NSView *h2 = weakHit;
                    if (!s2 || !w2 || !v2 || !h2 || ![s2 entryForView:v2]) {
                        reply(@{@"ok": @NO, @"error": @"Target window closed before mouseDown"}, nil);
                        return;
                    }
                    NSInteger wNum2 = w2.windowNumber;
                    NSTimeInterval downTs = NSProcessInfo.processInfo.systemUptime;
                    NSInteger downNum = ++s2.smokeEventNumber;
                    NSEvent *down = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown
                                                       location:winPt
                                                  modifierFlags:0
                                                      timestamp:downTs
                                                   windowNumber:wNum2
                                                        context:nil
                                                    eventNumber:downNum
                                                     clickCount:1
                                                       pressure:1.0];
                    [h2 mouseDown:down];
                    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
                        MorrowWebView *s3 = weakSelf;
                        NSWindow *w3 = weakWin;
                        WKWebView *v3 = weakView;
                        NSView *h3 = weakHit;
                        if (!s3 || !w3 || !v3 || !h3 || ![s3 entryForView:v3]) {
                            reply(@{@"ok": @NO, @"error": @"Target window closed before mouseUp"}, nil);
                            return;
                        }
                        NSInteger wNum3 = w3.windowNumber;
                        NSTimeInterval upTs = NSProcessInfo.processInfo.systemUptime;
                        NSInteger upNum = ++s3.smokeEventNumber;
                        NSEvent *up = [NSEvent mouseEventWithType:NSEventTypeLeftMouseUp
                                                         location:winPt
                                                    modifierFlags:0
                                                        timestamp:upTs
                                                     windowNumber:wNum3
                                                          context:nil
                                                      eventNumber:upNum
                                                       clickCount:1
                                                         pressure:0.0];
                        [h3 mouseUp:up];
                        if (!doubleClick) {
                            reply(@{
                                @"ok": @YES,
                                @"hitView": hitName,
                                @"flipped": @(v3.isFlipped),
                                @"winX": @(winPt.x),
                                @"winY": @(winPt.y),
                                @"isKey": @(w3.isKeyWindow),
                            }, nil);
                            return;
                        }
                        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 15 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
                            MorrowWebView *s4 = weakSelf;
                            NSWindow *w4 = weakWin;
                            WKWebView *v4 = weakView;
                            NSView *h4 = weakHit;
                            if (!s4 || !w4 || !v4 || !h4 || ![s4 entryForView:v4]) {
                                reply(@{@"ok": @NO, @"error": @"Target window closed before second mouseDown"}, nil);
                                return;
                            }
                            NSInteger wNum4 = w4.windowNumber;
                            NSTimeInterval down2Ts = NSProcessInfo.processInfo.systemUptime;
                            NSInteger down2Num = ++s4.smokeEventNumber;
                            NSEvent *down2 = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown
                                                                location:winPt
                                                           modifierFlags:0
                                                               timestamp:down2Ts
                                                            windowNumber:wNum4
                                                                 context:nil
                                                             eventNumber:down2Num
                                                              clickCount:2
                                                                pressure:1.0];
                            [h4 mouseDown:down2];
                            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 25 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
                                MorrowWebView *s5 = weakSelf;
                                NSWindow *w5 = weakWin;
                                WKWebView *v5 = weakView;
                                NSView *h5 = weakHit;
                                if (!s5 || !w5 || !v5 || !h5 || ![s5 entryForView:v5]) {
                                    reply(@{@"ok": @NO, @"error": @"Target window closed before second mouseUp"}, nil);
                                    return;
                                }
                                NSInteger wNum5 = w5.windowNumber;
                                NSTimeInterval up2Ts = NSProcessInfo.processInfo.systemUptime;
                                NSInteger up2Num = ++s5.smokeEventNumber;
                                NSEvent *up2 = [NSEvent mouseEventWithType:NSEventTypeLeftMouseUp
                                                                  location:winPt
                                                             modifierFlags:0
                                                                 timestamp:up2Ts
                                                              windowNumber:wNum5
                                                                   context:nil
                                                               eventNumber:up2Num
                                                                clickCount:2
                                                                  pressure:0.0];
                                [h5 mouseUp:up2];
                                reply(@{
                                    @"ok": @YES,
                                    @"hitView": hitName,
                                    @"flipped": @(v5.isFlipped),
                                    @"winX": @(winPt.x),
                                    @"winY": @(winPt.y),
                                    @"isKey": @(w5.isKeyWindow),
                                }, nil);
                            });
                        });
                    });
                });
            });
            return;
        }
        if (main && [action isEqual:@"titlebarDragState"]) {
            reply(@{
                @"dragCount": @(self.smokeTitlebarDragCount),
                @"zoomCount": @(self.smokeTitlebarZoomCount),
                @"lastAction": self.smokeLastTitlebarAction ?: NSNull.null,
                @"isInsetSubclass": [self.webView isKindOfClass:MorrowInsetTitlebarWebView.class] ? @YES : @NO,
            }, nil);
            return;
        }
        if (main && [action isEqual:@"secondaryClosedCount"]) {
            reply(@(self.smokeSecondaryClosedCount), nil);
            return;
        }
        if (main && [action isEqual:@"armTerminateOnFinish"]) {
            self.smokeTerminateOnFinish = YES;
            reply(@YES, nil);
            return;
        }
        if (main && [action isEqual:@"simulateOpenUrls"]) {
            NSArray *rawUrls = [payload[@"urls"] isKindOfClass:NSArray.class] ? payload[@"urls"] : @[];
            NSMutableArray<NSURL *> *parsed = [NSMutableArray new];
            for (id item in rawUrls) {
                if (![item isKindOfClass:NSString.class]) continue;
                NSURL *url = [NSURL URLWithString:item];
                if (url) [parsed addObject:url];
            }
            [self application:NSApp openURLs:parsed];
            reply(@{
                @"readerOpen": self.readerWindow ? @YES : @NO,
                @"childWindowCount": @(self.window.childWindows.count),
                @"lastLinkNotice": self.lastLinkNotice ?: NSNull.null,
                @"linkNoticeCount": @(self.linkNoticeCount),
            }, nil);
            return;
        }
        if (main && [action isEqual:@"closeComposeWindows"]) {
            for (ComposeWindow *compose in self.composeWindows.allValues) {
                [compose.window performClose:nil];
            }
            reply(@YES, nil);
            return;
        }
        if (main && [action isEqual:@"reopenApp"]) {
            BOOL hasVisible = [payload[@"hasVisibleWindows"] boolValue];
            BOOL handled = [self applicationShouldHandleReopen:NSApp hasVisibleWindows:hasVisible];
            reply(@{
                @"handled": handled ? @YES : @NO,
                @"mainVisible": (self.window && self.window.isVisible) ? @YES : @NO,
                @"shellClosed": self.shellClosed ? @YES : @NO,
            }, nil);
            return;
        }
        if (main && [action isEqual:@"receiptState"]) {
            NSMutableArray<NSString *> *composeTitles = [NSMutableArray new];
            for (ComposeWindow *compose in self.composeWindows.allValues) {
                [composeTitles addObject:compose.window.title ?: @""];
            }
            reply(@{
                @"mainVisible": (self.window && self.window.isVisible) ? @YES : @NO,
                @"shellClosed": self.shellClosed ? @YES : @NO,
                @"readerOpen": self.readerWindow ? @YES : @NO,
                @"childWindowCount": @(self.window.childWindows.count),
                @"composeCount": @(self.composeWindows.count),
                @"composeTitles": composeTitles,
                @"pdfOpen": self.pdfWindow ? @YES : @NO,
                @"readersClosed": @(self.smokeReadersClosed),
                @"openPanelCount": @(self.smokeOpenPanelCount),
                @"lastLinkNotice": self.lastLinkNotice ?: NSNull.null,
                @"linkNoticeCount": @(self.linkNoticeCount),
                @"coldStartLinkCount": @(self.coldStartLinkCount),
                @"lastReaderKeepUnread": self.lastReaderKeepUnread ? @YES : @NO,
                @"pasteboardUnchanged": ([NSPasteboard generalPasteboard].changeCount == self.initialPasteboardChangeCount) ? @YES : @NO,
            }, nil);
            return;
        }
        if ((main || reader) && [action isEqual:@"inspectWindowChrome"]) {
            NSDictionary *(^describeWin)(NSWindow *) = ^NSDictionary *(NSWindow *w) {
                if (!w) return nil;
                return @{
                    @"appearance": w.appearance ? (w.appearance.name ?: @"") : NSNull.null,
                    @"backgroundColorHex": hexStringForColor(w.backgroundColor),
                    @"contentMinSize": @{
                        @"width": @(w.contentMinSize.width),
                        @"height": @(w.contentMinSize.height),
                    },
                    @"fullSizeContentView": ((w.styleMask & NSWindowStyleMaskFullSizeContentView) != 0) ? @YES : @NO,
                    @"titlebarAppearsTransparent": w.titlebarAppearsTransparent ? @YES : @NO,
                    @"titleVisibility": (w.titleVisibility == NSWindowTitleHidden) ? @"hidden" : @"visible",
                };
            };
            NSMutableArray *composeList = [NSMutableArray new];
            for (NSNumber *cid in self.composeWindows) {
                NSDictionary *desc = describeWin(self.composeWindows[cid].window);
                if (desc) {
                    NSMutableDictionary *entry = [desc mutableCopy];
                    entry[@"id"] = cid;
                    [composeList addObject:entry];
                }
            }
            NSMutableArray *translateList = [NSMutableArray new];
            for (NSNumber *tid in self.translateWindows) {
                NSDictionary *desc = describeWin(self.translateWindows[tid]);
                if (desc) {
                    NSMutableDictionary *entry = [desc mutableCopy];
                    entry[@"id"] = tid;
                    [translateList addObject:entry];
                }
            }
            reply(@{
                @"theme": self.currentTheme ?: NSNull.null,
                @"main": describeWin(self.window) ?: NSNull.null,
                @"reader": describeWin(self.readerWindow) ?: NSNull.null,
                @"pdf": describeWin(self.pdfWindow) ?: NSNull.null,
                @"compose": composeList,
                @"translate": translateList,
            }, nil);
            return;
        }
        if (main && [action isEqual:@"verifyMainBoundsRoundTrip"]) {
            if (!self.window) {
                reply(@{@"ok": @NO, @"error": @"Missing main window"}, nil);
                return;
            }
            CGFloat targetW = [payload[@"width"] isKindOfClass:NSNumber.class] ? [payload[@"width"] doubleValue] : 840.0;
            CGFloat targetH = [payload[@"height"] isKindOfClass:NSNumber.class] ? [payload[@"height"] doubleValue] : 540.0;
            [self.window setContentSize:NSMakeSize(targetW, targetH)];
            NSRect beforeFrame = self.window.frame;
            [self saveWindowState:self.window kind:@"main"];

            WKWebViewConfiguration *probeConfig = [WKWebViewConfiguration new];
            probeConfig.websiteDataStore = [WKWebsiteDataStore nonPersistentDataStore];
            WKWebView *probeView = [[WKWebView alloc] initWithFrame:NSMakeRect(0, 0, 1240, 792) configuration:probeConfig];
            NSWindow *probeWindow = [self makeWindow:NSMakeRect(0, 0, 1240, 792) view:probeView kind:@"main"];
            NSRect restoredFrame = probeWindow.frame;
            NSRect restoredContent = [probeWindow contentRectForFrameRect:restoredFrame];
            BOOL restoredFullSize = (probeWindow.styleMask & NSWindowStyleMaskFullSizeContentView) != 0;
            BOOL restoredTransparent = probeWindow.titlebarAppearsTransparent;
            NSString *restoredTitleVis = (probeWindow.titleVisibility == NSWindowTitleHidden) ? @"hidden" : @"visible";

            [self saveWindowState:probeWindow kind:@"main"];
            NSDictionary *placedAgain = [self rustReply:@{@"source": @"placeWindow", @"request": @{
                @"kind": @"main", @"width": @(1160), @"height": @(760), @"displays": @[]
            }}][@"value"][@"bounds"];
            double placedHeight = [placedAgain[@"height"] doubleValue];
            double placedWidth = [placedAgain[@"width"] doubleValue];

            probeWindow.delegate = nil;
            probeWindow.contentView = nil;
            [probeWindow close];

            double heightDelta = restoredFrame.size.height - beforeFrame.size.height;
            double widthDelta = restoredFrame.size.width - beforeFrame.size.width;
            double placedHeightDelta = placedHeight - beforeFrame.size.height;
            reply(@{
                @"ok": (heightDelta == 0.0 && widthDelta == 0.0 && placedHeightDelta == 0.0) ? @YES : @NO,
                @"beforeWidth": @(beforeFrame.size.width),
                @"beforeHeight": @(beforeFrame.size.height),
                @"restoredFrameWidth": @(restoredFrame.size.width),
                @"restoredFrameHeight": @(restoredFrame.size.height),
                @"restoredContentHeight": @(restoredContent.size.height),
                @"placedWidth": @(placedWidth),
                @"placedHeight": @(placedHeight),
                @"widthDelta": @(widthDelta),
                @"heightDelta": @(heightDelta),
                @"placedHeightDelta": @(placedHeightDelta),
                @"fullSizeContentView": restoredFullSize ? @YES : @NO,
                @"titlebarAppearsTransparent": restoredTransparent ? @YES : @NO,
                @"titleVisibility": restoredTitleVis,
            }, nil);
            return;
        }
        if (main && [action isEqual:@"simulateFullScreenNotification"]) {
            BOOL enter = [payload[@"enter"] boolValue];
            BOOL nonMain = [payload[@"nonMain"] boolValue];
            id targetObj = nonMain ? [NSObject new] : self.window;
            NSNotificationName name = enter ? NSWindowDidEnterFullScreenNotification : NSWindowDidExitFullScreenNotification;
            NSNotification *note = [NSNotification notificationWithName:name object:targetObj];
            if (enter) {
                [self windowDidEnterFullScreen:note];
            } else {
                [self windowDidExitFullScreen:note];
            }
            reply(@YES, nil);
            return;
        }
        if (main && [action isEqual:@"verifySystemAppearanceReset"]) {
            NSString *prev = self.currentTheme;
            [self applyThemeToAllWindows:@"system"];
            BOOL systemNil = (self.window != nil && self.window.appearance == nil);
            [self applyThemeToAllWindows:prev];
            BOOL restored = (prev == nil)
                ? (self.window.appearance == nil)
                : ([prev isEqualToString:@"dark"]
                    ? [self.window.appearance.name isEqualToString:NSAppearanceNameDarkAqua]
                    : [self.window.appearance.name isEqualToString:NSAppearanceNameAqua]);
            reply(@{
                @"ok": (systemNil && restored) ? @YES : @NO,
                @"systemAppearanceIsNil": systemNil ? @YES : @NO,
                @"restored": restored ? @YES : @NO,
            }, nil);
            return;
        }
        if (main && [action isEqual:@"triggerAboutMenu"]) {
            [self openAboutMenu:nil];
            reply(@YES, nil);
            return;
        }
        if (main && [action isEqual:@"inspectMainMenu"]) {
            NSMutableArray *submenus = [NSMutableArray new];
            NSMenuItem *previewItem = nil;
            NSMenuItem *reloadItem = nil;
            for (NSMenuItem *top in NSApp.mainMenu.itemArray) {
                NSMenu *submenu = top.submenu;
                if (!submenu) continue;
                NSMutableArray *items = [NSMutableArray new];
                for (NSMenuItem *item in submenu.itemArray) {
                    if (item.action == @selector(previewReaderPdf:)) previewItem = item;
                    if (item.action == @selector(reloadActiveView:)) reloadItem = item;
                    [items addObject:@{
                        @"title": item.title ?: @"",
                        @"separator": @(item.isSeparatorItem),
                        @"action": item.action ? NSStringFromSelector(item.action) : @"",
                        @"keyEquivalent": item.keyEquivalent ?: @"",
                        @"modifierMask": @(item.keyEquivalentModifierMask),
                        @"hasTarget": item.target != nil ? @YES : @NO,
                    }];
                }
                [submenus addObject:@{
                    @"title": submenu.title ?: @"",
                    @"items": items,
                }];
            }
            if (previewItem) [previewItem.menu update];
            if (reloadItem) [reloadItem.menu update];
            NSMenu *windowSubmenu = NSApp.mainMenu.itemArray.lastObject.submenu;
            reply(@{
                @"windowsMenuTitle": NSApp.windowsMenu.title ?: NSNull.null,
                @"windowsMenuMatches": (NSApp.windowsMenu != nil && NSApp.windowsMenu == windowSubmenu) ? @YES : @NO,
                @"previewEnabledOnMain": (previewItem && previewItem.enabled) ? @YES : @NO,
                @"reloadEnabledOnMain": (reloadItem && reloadItem.enabled) ? @YES : @NO,
                @"submenus": submenus,
            }, nil);
            return;
        }
        if (main && [action isEqual:@"smokeMenuDispatch"]) {
            NSString *targetKind = [payload[@"target"] isKindOfClass:NSString.class] ? payload[@"target"] : @"main";
            NSWindow *win = self.window;
            WKWebView *targetView = self.webView;
            if ([targetKind isEqual:@"compose"] && [payload[@"composeId"] isKindOfClass:NSNumber.class]) {
                ComposeWindow *compose = self.composeWindows[payload[@"composeId"]];
                win = compose.window;
                targetView = compose.view;
            } else if ([targetKind isEqual:@"reader"]) {
                win = self.readerWindow;
                targetView = self.readerView;
            } else if ([targetKind isEqual:@"translate"] && [payload[@"translateId"] isKindOfClass:NSNumber.class]) {
                win = self.translateWindows[payload[@"translateId"]];
                targetView = (WKWebView *)win.contentView;
            }
            if (!win || !targetView) {
                reply(@{@"ok": @NO, @"error": @"missing target window"}, nil);
                return;
            }
            if (win.firstResponder == win) [win makeFirstResponder:targetView];
            NSString *key = [payload[@"key"] isKindOfClass:NSString.class] ? payload[@"key"] : nil;
            if (!key.length) {
                reply(@{@"ok": @NO, @"error": @"missing key"}, nil);
                return;
            }
            BOOL shift = [payload[@"shift"] boolValue];
            BOOL option = [payload[@"option"] boolValue];
            NSEventModifierFlags flags = NSEventModifierFlagCommand;
            if (shift) flags |= NSEventModifierFlagShift;
            if (option) flags |= NSEventModifierFlagOption;
            NSString *charsIgnoring = shift ? key.uppercaseString : key.lowercaseString;
            unsigned short keyCode = 0;
            NSString *lowerKey = charsIgnoring.lowercaseString;
            if ([lowerKey isEqualToString:@"f"]) keyCode = 3;
            else if ([lowerKey isEqualToString:@"z"]) keyCode = 6;
            else if ([lowerKey isEqualToString:@"w"]) keyCode = 13;
            else if ([lowerKey isEqualToString:@"r"]) keyCode = 15;
            else if ([lowerKey isEqualToString:@"="]) keyCode = 24;
            else if ([lowerKey isEqualToString:@"-"]) keyCode = 27;
            else if ([lowerKey isEqualToString:@"0"]) keyCode = 29;
            else if ([lowerKey isEqualToString:@"p"]) keyCode = 35;
            else if ([lowerKey isEqualToString:@","]) keyCode = 43;
            else if ([lowerKey isEqualToString:@"n"]) keyCode = 45;
            NSEvent *event = [NSEvent keyEventWithType:NSEventTypeKeyDown
                                              location:NSZeroPoint
                                         modifierFlags:flags
                                             timestamp:0
                                          windowNumber:win.windowNumber
                                               context:nil
                                            characters:charsIgnoring
                           charactersIgnoringModifiers:charsIgnoring
                                             isARepeat:NO
                                               keyCode:keyCode];
            NSEventModifierFlags relevantMask = NSEventModifierFlagCommand | NSEventModifierFlagShift | NSEventModifierFlagOption | NSEventModifierFlagControl;
            NSMenuItem *matchedItem = nil;
            for (NSMenuItem *top in NSApp.mainMenu.itemArray) {
                for (NSMenuItem *item in top.submenu.itemArray) {
                    if (item.isSeparatorItem || !item.keyEquivalent.length) continue;
                    NSEventModifierFlags itemFlags = item.keyEquivalentModifierMask & relevantMask;
                    if ([item.keyEquivalent isEqualToString:charsIgnoring] && itemFlags == flags) {
                        matchedItem = item;
                        break;
                    }
                }
                if (matchedItem) break;
            }
            BOOL windowHandled = NO;
            BOOL menuHandled = NO;
            BOOL responderDispatched = NO;
            if (NSApp.keyWindow == win) {
                windowHandled = [win performKeyEquivalent:event];
                if (!windowHandled) {
                    menuHandled = [NSApp.mainMenu performKeyEquivalent:event];
                }
            } else if (matchedItem && matchedItem.action) {
                if (!matchedItem.target) {
                    // Background Accessory smoke windows have NSApp.keyWindow == nil when another app is active;
                    // dispatch the matched NSApp.mainMenu action along the target window's responder chain.
                    responderDispatched = [win.firstResponder tryToPerform:matchedItem.action with:matchedItem];
                } else if (matchedItem.target == self && [self validateMenuItem:matchedItem]) {
                    menuHandled = [NSApp sendAction:matchedItem.action to:matchedItem.target from:matchedItem];
                }
            }
            reply(@{
                @"ok": @YES,
                @"matchedAction": matchedItem.action ? NSStringFromSelector(matchedItem.action) : @"",
                @"windowHandled": windowHandled ? @YES : @NO,
                @"menuHandled": menuHandled ? @YES : @NO,
                @"responderDispatched": responderDispatched ? @YES : @NO,
                @"miniaturizable": ((win.styleMask & NSWindowStyleMaskMiniaturizable) != 0) ? @YES : @NO,
                @"firstResponder": NSStringFromClass([win.firstResponder class]) ?: @"",
            }, nil);
            return;
        }
    }
    if ((main || identifier) && invoke && self.smoke.length && [channel isEqual:@"compose:smokeWindow"]) {
        id payload = message.body[@"payload"];
        if (identifier || [payload isKindOfClass:NSDictionary.class]) {
            NSNumber *target = identifier ?: payload[@"id"];
            ComposeWindow *compose = [target isKindOfClass:NSNumber.class] ? self.composeWindows[target] : nil;
            if (!identifier && [payload[@"close"] isEqual:@YES]) [compose.window performClose:nil];
            reply(compose.window.title ?: NSNull.null, nil);
            return;
        }
    }
    if (invoke && self.smoke.length && [channel isEqual:@"translate:smokeWindow"]) {
        id payload = message.body[@"payload"];
        if (translateID) {
            self.translateSmoke[translateID] = @"ready";
            reply(@YES, nil);
            return;
        }
        if (main && [payload isKindOfClass:NSDictionary.class] && [payload[@"id"] isKindOfClass:NSNumber.class]) {
            NSNumber *target = payload[@"id"];
            if ([payload[@"close"] isEqual:@YES]) [self.translateWindows[target] performClose:nil];
            reply(self.translateSmoke[target] ?: (self.translateWindows[target] ? @"loading" : NSNull.null), nil);
            return;
        }
    }
    if ((reader || translateID) && invoke && [channel isEqual:@"host:closeSecondaryWindow"]) {
        if (data.length > 4096) {
            reply(nil, @"Invalid bridge request");
            return;
        }
        NSWindow *win = message.webView.window;
        if (self.smoke.length) {
            self.smokeSecondaryClosedCount++;
            if (reader) {
                self.smokeReaderClosedViaScript = YES;
                self.smokeReadersClosed++;
            }
        }
        reply(@YES, nil);
        if (win) {
            dispatch_async(dispatch_get_main_queue(), ^{
                [win performClose:nil];
            });
        }
        return;
    }
    if (main && [channel isEqual:@"app:quitScheduledShown"]) {
        id payload = message.body[@"payload"];
        NSString *nonce = [payload isKindOfClass:NSDictionary.class] && [payload[@"nonce"] isKindOfClass:NSString.class]
            ? payload[@"nonce"] : nil;
        if (nonce.length && [self.pendingQuitNonce isEqualToString:nonce]) {
            self.pendingQuitShown = YES;
        }
    } else if (main && [channel isEqual:@"app:quitScheduledChoice"]) {
        id payload = message.body[@"payload"];
        NSString *nonce = [payload isKindOfClass:NSDictionary.class] && [payload[@"nonce"] isKindOfClass:NSString.class]
            ? payload[@"nonce"] : nil;
        if (nonce.length && [self.pendingQuitNonce isEqualToString:nonce]) {
            self.pendingQuitNonce = nil;
            self.pendingQuitShown = NO;
        }
    }

    NSNumber *readerID = reader ? @(self.readerId) : nil;
    NSNumber *childID = translateID ?: (identifier ?: readerID);
    PendingWebReply *pending = [PendingWebReply new];
    pending.replyHandler = reply;
    pending.webView = message.webView;
    pending.reader = reader;
    pending.pdf = pdf;
    pending.composeID = identifier;
    pending.translateID = translateID;
    pending.channel = [channel isKindOfClass:NSString.class] ? (NSString *)channel : nil;

    id rawPayload = message.body[@"payload"];
    if ([pending.channel isEqualToString:@"config:setTheme"]
        || [pending.channel isEqualToString:@"settings:save"]) {
        pending.themeCandidate = normalizedThemeValue(rawPayload);
    }
    NSDictionary *payloadDict = [rawPayload isKindOfClass:NSDictionary.class] ? (NSDictionary *)rawPayload : nil;
    if ((main || reader) && invoke && [channel isEqual:@"reader:openExternalLink"]) {
        if (data.length > 4096) {
            reply(nil, @"Invalid bridge request");
            return;
        }
        NSString *raw = [payloadDict[@"url"] isKindOfClass:NSString.class] ? payloadDict[@"url"] : nil;
        [self openExternalLink:raw pending:pending];
        return;
    }
    BOOL emlExport = (main || reader) && invoke && [channel isEqual:@"mail:exportLocalMessage"];
    if ([pending.channel isEqualToString:@"mail:revealSavedAttachment"] ||
        (emlExport && [payloadDict[@"action"] isEqual:@"reveal"])) {
        pending.revealToken = [payloadDict[@"token"] isKindOfClass:NSString.class] ? payloadDict[@"token"] : nil;
    }
    if ((main || reader) && invoke && [pending.channel isEqualToString:@"mail:cancelAttachmentRequest"] && payloadDict) {
        NSString *cancelKey = attachmentPanelKey(reader, payloadDict[@"requestId"]);
        NSMutableDictionary *activeEntry = cancelKey.length ? self.activeSavePanels[cancelKey] : nil;
        if (activeEntry && activeEntry[@"originView"] == message.webView) {
            activeEntry[@"cancelled"] = @YES;
            id activePanel = activeEntry[@"panel"];
            [self.activeSavePanels removeObjectForKey:cancelKey];
            if ([activePanel respondsToSelector:@selector(cancel:)]) {
                [activePanel cancel:nil];
            }
            reply(@{ @"success": @YES, @"data": @YES }, nil);
            return;
        }
    }

    BOOL canUsePanel = invoke && (!self.smoke.length || (self.liveSmoke && self.smokeNativePanelQueue.count > 0));
    if (canUsePanel && [channel isKindOfClass:NSString.class]) {
        NSDictionary *p = payloadDict ?: @{};
        BOOL isCancelled = payloadHasCancelledFlag(p);
        BOOL isOpenMulti = main && ([channel isEqual:@"mail:mboxPick"] || [channel isEqual:@"mail:emlPick"])
            && !isCancelled;
        BOOL isOpenJson = main && [channel isEqual:@"mail:importGoogleOauth"]
            && !isCancelled;
        BOOL isOpenEmlDirectory = main && emlExport && [p[@"action"] isEqual:@"chooseBatchFolder"]
            && !p[@"directory"] && !isCancelled;
        BOOL isOpenDir = isOpenEmlDirectory || ((main || reader) && [channel isEqual:@"mail:attachmentSaveList"]
            && [p[@"action"] isEqual:@"prepare"] && !isCancelled);
        BOOL isSaveAttachment = (main || reader) && [channel isEqual:@"mail:downloadAttachment"]
            && !isCancelled;
        BOOL isSaveZip = (main || reader) && [channel isEqual:@"mail:downloadAttachmentsZip"]
            && !isCancelled;
        BOOL isSaveEml = emlExport && (!p[@"action"] || [p[@"action"] isEqual:@"saveSingle"]) && !isCancelled;
        BOOL isSaveMbox = main && [channel isEqual:@"mail:exportLocalMbox"]
            && [p[@"action"] isEqual:@"save"] && !isCancelled;
        BOOL isSaveTimeline = (main || reader) && [channel isEqual:@"timeline:export"];
        BOOL isSaveDebugLog = main && [channel isEqual:@"host:getDebugLog"]
            && [p[@"action"] isEqual:@"export"]
            && !isCancelled;

        if (isOpenMulti || isOpenJson || isOpenDir || isSaveAttachment || isSaveZip || isSaveEml || isSaveMbox || isSaveTimeline || isSaveDebugLog) {
            NSString *sourceName = reader ? @"reader" : @"main";
            uint64_t originReaderId = self.readerId;
            WKWebView *originView = message.webView;
            NSMutableDictionary *nextBody = [message.body mutableCopy];
            NSMutableDictionary *nextPayload = [p mutableCopy];
            if (isOpenMulti) {
                [nextPayload removeObjectForKey:@"paths"];
                [nextPayload removeObjectForKey:@"filePaths"];
                [nextPayload removeObjectForKey:@"cancelled"];
                [nextPayload removeObjectForKey:@"canceled"];
            }
            if (isOpenJson) {
                [nextPayload removeObjectForKey:@"json"];
                [nextPayload removeObjectForKey:@"raw"];
                [nextPayload removeObjectForKey:@"filePath"];
                [nextPayload removeObjectForKey:@"cancelled"];
                [nextPayload removeObjectForKey:@"canceled"];
            }
            if (isOpenDir) {
                [nextPayload removeObjectForKey:@"directory"];
                [nextPayload removeObjectForKey:@"cancelled"];
                [nextPayload removeObjectForKey:@"canceled"];
            }
            if (isSaveAttachment || isSaveZip) {
                [nextPayload removeObjectForKey:@"targetPath"];
                [nextPayload removeObjectForKey:@"path"];
                [nextPayload removeObjectForKey:@"filePath"];
                [nextPayload removeObjectForKey:@"directory"];
                [nextPayload removeObjectForKey:@"cancelled"];
                [nextPayload removeObjectForKey:@"canceled"];
            }
            if (isSaveMbox) {
                [nextPayload removeObjectForKey:@"filePath"];
                [nextPayload removeObjectForKey:@"destination"];
                [nextPayload removeObjectForKey:@"path"];
                [nextPayload removeObjectForKey:@"cancelled"];
                [nextPayload removeObjectForKey:@"canceled"];
            }
            if (emlExport) {
                [nextPayload removeObjectForKey:@"filePath"];
                [nextPayload removeObjectForKey:@"destination"];
                [nextPayload removeObjectForKey:@"path"];
                [nextPayload removeObjectForKey:@"directory"];
                [nextPayload removeObjectForKey:@"cancelled"];
                [nextPayload removeObjectForKey:@"canceled"];
            }
            if (isSaveTimeline || isSaveDebugLog) {
                [nextPayload removeObjectForKey:@"targetPath"];
                [nextPayload removeObjectForKey:@"path"];
                [nextPayload removeObjectForKey:@"cancelled"];
                [nextPayload removeObjectForKey:@"canceled"];
            }

            void (^dispatchWithPayload)(NSDictionary *, NSString *) = ^(NSDictionary *injectedPayload, NSString *validationError) {
                if (![self entryForView:originView] || (reader && self.readerId != originReaderId)) {
                    reply(nil, @"Window closed");
                    return;
                }
                if (validationError.length) {
                    reply(@{
                        @"success": @NO,
                        @"error": @{
                            @"code": @"invalid",
                            @"message": validationError,
                            @"status": @0,
                            @"retryable": @NO
                        }
                    }, nil);
                    return;
                }
                if (injectedPayload) {
                    nextBody[@"payload"] = injectedPayload;
                }
                id reqPayload = reader ? @{ @"id": @(originReaderId), @"body": nextBody } : nextBody;
                NSMutableDictionary *req = [@{ @"source": sourceName, @"request": reqPayload } mutableCopy];
                BOOL panelAuthorized = (isOpenMulti && [injectedPayload[@"paths"] isKindOfClass:NSArray.class] && [injectedPayload[@"paths"] count] > 0)
                    || (isOpenJson && injectedPayload[@"filePath"])
                    || (isOpenDir && injectedPayload[@"directory"])
                    || ((isSaveAttachment || isSaveZip || isSaveTimeline || isSaveDebugLog) && injectedPayload[@"targetPath"])
                    || ((isSaveEml || isSaveMbox) && injectedPayload[@"filePath"]);
                if (panelAuthorized) {
                    req[@"shellSaveAuthorized"] = @YES;
                }
                [self sendAsyncRequest:req pending:pending];
            };

            if (self.liveSmoke && self.smokeNativePanelQueue.count > 0) {
                NSDictionary *sim = [self.smokeNativePanelQueue.firstObject isKindOfClass:NSDictionary.class]
                    ? (NSDictionary *)self.smokeNativePanelQueue.firstObject : @{};
                [self.smokeNativePanelQueue removeObjectAtIndex:0];
                if ([sim[@"cancelled"] isEqual:@YES]) {
                    if (!isSaveTimeline) {
                        nextPayload[@"cancelled"] = @YES;
                    }
                    dispatchWithPayload(nextPayload, nil);
                    return;
                }
                if (isOpenMulti) {
                    NSArray *rawPaths = [sim[@"paths"] isKindOfClass:NSArray.class] ? sim[@"paths"] : @[];
                    NSMutableArray<NSString *> *safePaths = [NSMutableArray new];
                    for (id item in rawPaths) {
                        if (![item isKindOfClass:NSString.class] || !isSafeRegularSingleLinkFile((NSString *)item)) {
                            dispatchWithPayload(nil, @"Refusing to open a symbolic or hard link.");
                            return;
                        }
                        [safePaths addObject:(NSString *)item];
                    }
                    nextPayload[@"paths"] = safePaths;
                    dispatchWithPayload(nextPayload, nil);
                    return;
                }
                if (isOpenJson) {
                    NSString *fp = [sim[@"path"] isKindOfClass:NSString.class] ? sim[@"path"] : @"";
                    if (!isSafeRegularSingleLinkFile(fp)) {
                        dispatchWithPayload(nil, @"Refusing to open a symbolic or hard link.");
                        return;
                    }
                    nextPayload[@"filePath"] = fp;
                    dispatchWithPayload(nextPayload, nil);
                    return;
                }
                if (isOpenDir) {
                    NSString *dp = [sim[@"directory"] isKindOfClass:NSString.class] ? sim[@"directory"] : @"";
                    if (!isSafeRegularDir(dp)) {
                        dispatchWithPayload(nil, @"Refusing to use a symbolic link directory.");
                        return;
                    }
                    nextPayload[@"directory"] = dp;
                    dispatchWithPayload(nextPayload, nil);
                    return;
                }
                NSString *sp = [sim[@"path"] isKindOfClass:NSString.class] ? sim[@"path"] : @"";
                if (!isSafeSaveTargetPath(sp)) {
                    dispatchWithPayload(nil, @"Refusing to write to a symbolic or hard link.");
                    return;
                }
                if (isSaveAttachment || isSaveZip || isSaveTimeline || isSaveDebugLog) {
                    nextPayload[@"targetPath"] = sp;
                } else {
                    nextPayload[@"filePath"] = sp;
                }
                dispatchWithPayload(nextPayload, nil);
                return;
            }

            NSWindow *sheetWindow = originView.window;
            NSString *panelKey = attachmentPanelKey(reader, p[@"requestId"]);
            if ((isOpenDir || isSaveAttachment || isSaveZip) && panelKey.length) {
                NSMutableDictionary *existingEntry = self.activeSavePanels[panelKey];
                if (existingEntry && existingEntry[@"originView"] == originView) {
                    dispatchWithPayload(nil, @"This attachment request is already running.");
                    return;
                }
            }
            __weak typeof(self) weakSelf = self;
            if (isOpenMulti || isOpenJson || isOpenDir) {
                NSOpenPanel *panel = [NSOpenPanel openPanel];
                panel.resolvesAliases = NO;
                panel.canChooseFiles = !isOpenDir;
                panel.canChooseDirectories = isOpenDir;
                panel.canCreateDirectories = isOpenDir;
                panel.allowsMultipleSelection = isOpenMulti;
                if (isOpenJson) {
                    panel.allowedFileTypes = @[@"json"];
                }
                NSMutableDictionary *panelEntry = nil;
                if (isOpenDir && panelKey.length) {
                    panelEntry = [@{ @"panel": panel, @"originView": originView, @"cancelled": @NO } mutableCopy];
                    self.activeSavePanels[panelKey] = panelEntry;
                }
                void (^onOpen)(NSModalResponse) = ^(NSModalResponse resp) {
                    __strong typeof(weakSelf) strongSelf = weakSelf;
                    if (strongSelf && panelKey.length && strongSelf.activeSavePanels[panelKey] == panelEntry) {
                        [strongSelf.activeSavePanels removeObjectForKey:panelKey];
                    }
                    if (resp != NSModalResponseOK || [panelEntry[@"cancelled"] isEqual:@YES]) {
                        nextPayload[@"cancelled"] = @YES;
                        dispatchWithPayload(nextPayload, nil);
                        return;
                    }
                    if (isOpenMulti) {
                        NSMutableArray<NSString *> *paths = [NSMutableArray new];
                        for (NSURL *url in panel.URLs) {
                            if (!url.isFileURL || !isSafeRegularSingleLinkFile(url.path)) {
                                dispatchWithPayload(nil, @"Refusing to open a symbolic or hard link.");
                                return;
                            }
                            [paths addObject:url.path];
                            if (paths.count >= 21) break;
                        }
                        nextPayload[@"paths"] = paths;
                    } else if (isOpenJson) {
                        NSURL *url = panel.URL;
                        if (!url.isFileURL || !isSafeRegularSingleLinkFile(url.path)) {
                            dispatchWithPayload(nil, @"Refusing to open a symbolic or hard link.");
                            return;
                        }
                        nextPayload[@"filePath"] = url.path;
                    } else {
                        NSURL *url = panel.URL;
                        if (!url.isFileURL || !isSafeRegularDir(url.path)) {
                            dispatchWithPayload(nil, @"Refusing to use a symbolic link directory.");
                            return;
                        }
                        nextPayload[@"directory"] = url.path;
                    }
                    dispatchWithPayload(nextPayload, nil);
                };
                if (sheetWindow) [panel beginSheetModalForWindow:sheetWindow completionHandler:onOpen];
                else onOpen([panel runModal]);
                return;
            }

            NSSavePanel *panel = [NSSavePanel savePanel];
            panel.canCreateDirectories = YES;
            if (isSaveAttachment) {
                panel.nameFieldStringValue = proposedDownloadFilename(p);
            } else if (isSaveZip) {
                panel.nameFieldStringValue = sanitizePanelFilename(p[@"filename"], @"attachments.zip");
            } else if (isSaveEml) {
                panel.nameFieldStringValue = sanitizePanelFilename(p[@"filename"], @"message.eml");
            } else if (isSaveMbox) {
                panel.nameFieldStringValue = sanitizePanelFilename(p[@"filename"], @"local-mail.mbox");
            } else if (isSaveTimeline) {
                NSString *fmt = [p[@"format"] isKindOfClass:NSString.class] ? p[@"format"] : @"markdown";
                NSString *ext = [fmt isEqualToString:@"json"] ? @"json"
                    : ([fmt isEqualToString:@"pdf"] ? @"pdf"
                    : ([fmt isEqualToString:@"html"] ? @"html" : @"md"));
                panel.nameFieldStringValue = [NSString stringWithFormat:@"timeline.%@", ext];
            } else if (isSaveDebugLog) {
                panel.nameFieldStringValue = sanitizePanelFilename(p[@"filename"], @"morrow-debug-log.txt");
            }
            NSMutableDictionary *panelEntry = nil;
            if ((isSaveAttachment || isSaveZip) && panelKey.length) {
                panelEntry = [@{ @"panel": panel, @"originView": originView, @"cancelled": @NO } mutableCopy];
                self.activeSavePanels[panelKey] = panelEntry;
            }
            void (^onSave)(NSModalResponse) = ^(NSModalResponse resp) {
                __strong typeof(weakSelf) strongSelf = weakSelf;
                if (strongSelf && panelKey.length && strongSelf.activeSavePanels[panelKey] == panelEntry) {
                    [strongSelf.activeSavePanels removeObjectForKey:panelKey];
                }
                if (resp != NSModalResponseOK || [panelEntry[@"cancelled"] isEqual:@YES]) {
                    if (!isSaveTimeline) {
                        nextPayload[@"cancelled"] = @YES;
                    }
                    dispatchWithPayload(nextPayload, nil);
                    return;
                }
                NSURL *url = panel.URL;
                if (!url.isFileURL || !isSafeSaveTargetPath(url.path)) {
                    dispatchWithPayload(nil, @"Refusing to write to a symbolic or hard link.");
                    return;
                }
                if (isSaveAttachment || isSaveZip || isSaveTimeline || isSaveDebugLog) {
                    nextPayload[@"targetPath"] = url.path;
                } else {
                    nextPayload[@"filePath"] = url.path;
                }
                dispatchWithPayload(nextPayload, nil);
            };
            if (sheetWindow) [panel beginSheetModalForWindow:sheetWindow completionHandler:onSave];
            else onSave([panel runModal]);
            return;
        }
    }

    if ((main || reader) && invoke && [channel isEqual:@"mail:unsubscribe"]) {
        NSDictionary *p = payloadDict ?: @{};
        NSString *sourceName = reader ? @"reader" : @"main";
        uint64_t originReaderId = self.readerId;
        if (self.liveSmoke && self.smokeConfirmQueue.count > 0) {
            NSNumber *queued = self.smokeConfirmQueue.firstObject;
            [self.smokeConfirmQueue removeObjectAtIndex:0];
            NSMutableDictionary *nextBody = [message.body mutableCopy];
            NSMutableDictionary *nextPayload = [p mutableCopy];
            nextPayload[@"confirmed"] = [queued isEqual:@YES] ? @YES : @NO;
            nextBody[@"payload"] = nextPayload;
            id reqPayload = reader ? @{ @"id": @(originReaderId), @"body": nextBody } : nextBody;
            [self sendAsyncRequest:@{ @"source": sourceName, @"request": reqPayload } pending:pending];
            return;
        }
        if (!self.smoke.length) {
            WKWebView *originView = message.webView;
            NSWindow *sheetWindow = originView.window;
            NSMutableDictionary *nextBody = [message.body mutableCopy];
            NSMutableDictionary *nextPayload = [p mutableCopy];
            NSAlert *alert = [NSAlert new];
            alert.alertStyle = NSAlertStyleInformational;
            alert.messageText = @"Unsubscribe from this mailing list?";
            alert.informativeText = @"Confirm to send or open the sender's unsubscribe request. Cancel leaves this message untouched.";
            [alert addButtonWithTitle:@"Unsubscribe"];
            [alert addButtonWithTitle:@"Cancel"];
            void (^onAlert)(NSModalResponse) = ^(NSModalResponse resp) {
                if (![self entryForView:originView] || (reader && self.readerId != originReaderId)) {
                    reply(nil, @"Window closed");
                    return;
                }
                nextPayload[@"confirmed"] = (resp == NSAlertFirstButtonReturn) ? @YES : @NO;
                nextBody[@"payload"] = nextPayload;
                id reqPayload = reader ? @{ @"id": @(originReaderId), @"body": nextBody } : nextBody;
                [self sendAsyncRequest:@{ @"source": sourceName, @"request": reqPayload } pending:pending];
            };
            if (sheetWindow) [alert beginSheetModalForWindow:sheetWindow completionHandler:onAlert];
            else onAlert([alert runModal]);
            return;
        }
    }

    id bodyToSend = message.body;
    BOOL stripOpenMulti = main && invoke && ([channel isEqual:@"mail:mboxPick"] || [channel isEqual:@"mail:emlPick"]);
    BOOL stripOpenJson = main && invoke && [channel isEqual:@"mail:importGoogleOauth"];
    BOOL stripAttachmentSaveDir = (main || reader) && invoke && [channel isEqual:@"mail:attachmentSaveList"]
        && [payloadDict[@"action"] isEqual:@"prepare"];
    BOOL stripSaveAttachment = (main || reader) && invoke && [channel isEqual:@"mail:downloadAttachment"];
    BOOL stripSaveZip = (main || reader) && invoke && [channel isEqual:@"mail:downloadAttachmentsZip"];
    BOOL stripSaveMbox = main && invoke && [channel isEqual:@"mail:exportLocalMbox"]
        && [payloadDict[@"action"] isEqual:@"save"];
    BOOL stripTimelineExport = (main || reader) && invoke && [channel isEqual:@"timeline:export"];
    BOOL stripSaveDebugLog = main && invoke && [channel isEqual:@"host:getDebugLog"]
        && [payloadDict[@"action"] isEqual:@"export"];
    BOOL stripSaveEml = emlExport;
    BOOL bodySanitized = NO;
    if ((stripOpenMulti || stripOpenJson || stripAttachmentSaveDir || stripSaveAttachment || stripSaveZip || stripSaveMbox || stripTimelineExport || stripSaveDebugLog || stripSaveEml) && [bodyToSend isKindOfClass:NSDictionary.class]) {
        NSMutableDictionary *sanitizedBody = [bodyToSend mutableCopy];
        if (payloadDict) {
            NSMutableDictionary *sanitizedPayload = [payloadDict mutableCopy];
            if (stripOpenMulti) {
                [sanitizedPayload removeObjectForKey:@"paths"];
                [sanitizedPayload removeObjectForKey:@"filePaths"];
            }
            if (stripOpenJson) {
                [sanitizedPayload removeObjectForKey:@"json"];
                [sanitizedPayload removeObjectForKey:@"raw"];
                [sanitizedPayload removeObjectForKey:@"filePath"];
            }
            if (stripAttachmentSaveDir) {
                [sanitizedPayload removeObjectForKey:@"directory"];
            }
            if (stripSaveAttachment || stripSaveZip) {
                [sanitizedPayload removeObjectForKey:@"targetPath"];
                [sanitizedPayload removeObjectForKey:@"path"];
                [sanitizedPayload removeObjectForKey:@"filePath"];
                [sanitizedPayload removeObjectForKey:@"directory"];
            }
            if (stripSaveMbox) {
                [sanitizedPayload removeObjectForKey:@"filePath"];
                [sanitizedPayload removeObjectForKey:@"destination"];
                [sanitizedPayload removeObjectForKey:@"path"];
            }
            if (stripTimelineExport || stripSaveDebugLog) {
                [sanitizedPayload removeObjectForKey:@"targetPath"];
                [sanitizedPayload removeObjectForKey:@"path"];
            }
            if (stripSaveEml) {
                [sanitizedPayload removeObjectForKey:@"filePath"];
                [sanitizedPayload removeObjectForKey:@"destination"];
                [sanitizedPayload removeObjectForKey:@"path"];
                [sanitizedPayload removeObjectForKey:@"directory"];
            }
            sanitizedBody[@"payload"] = sanitizedPayload;
        }
        bodyToSend = sanitizedBody;
        bodySanitized = YES;
    }

    NSString *sourceName = pdf ? @"receiptPdf" : (translateID ? @"translate" : (identifier ? @"compose" : (reader ? @"reader" : @"main")));
    if (!bodySanitized) {
        [self sendAsyncRequestWithSource:sourceName childId:childID bodyJSON:data pending:pending];
    } else {
        NSDictionary *request = @{
            @"source": sourceName,
            @"request": childID ? @{@"id": childID, @"body": bodyToSend} : bodyToSend
        };
        [self sendAsyncRequest:request pending:pending];
    }
}

- (void)webView:(WKWebView *)webView didFinishNavigation:(__unused WKNavigation *)navigation {
    if (webView == self.receiptRenderView) {
        [webView createPDFWithConfiguration:[WKPDFConfiguration new] completionHandler:^(NSData *data, NSError *error) {
            if (webView != self.receiptRenderView) return;
            [self clearReceiptRenderView];
            if (!self.readerWindow || self.pdfWindow || self.shellClosed) return;
            if (error || !data.length) {
                if (self.smoke.length) [self fail:@"Could not render receipt PDF"];
                else NSBeep();
                return;
            }
            [self openPdfPreviewWithData:data];
        }];
        return;
    }
    NSNumber *identifier = [self composeIDForWindow:webView.window];
    if (identifier) {
        ComposeWindow *compose = self.composeWindows[identifier];
        compose.ready = YES;
        if (compose.closeRequested) [self requestComposeClose:compose];
    }
    if (webView == self.webView) {
        self.mainLoaded = YES;
        [self syncMainFullScreenDataset:((self.window.styleMask & NSWindowStyleMaskFullScreen) != 0)];
        [self consumePendingMessageLinks];
    }
    if (!self.smoke.length) {
        NSValue *viewKey = [NSValue valueWithNonretainedObject:webView];
        NSMutableDictionary *recState = self.webViewRecoveryState[viewKey];
        if ([recState[@"showToast"] boolValue]) {
            recState[@"showToast"] = @NO;
            NSString *toastJs =
                @"(() => {"
                "  if (!document.body || document.getElementById('morrow-webview-recovered-toast')) return;"
                "  const el = document.createElement('div');"
                "  el.id = 'morrow-webview-recovered-toast';"
                "  el.setAttribute('role', 'status');"
                "  el.textContent = 'View reloaded after an unexpected interruption.';"
                "  el.style.position = 'fixed';"
                "  el.style.bottom = '16px';"
                "  el.style.right = '16px';"
                "  el.style.zIndex = '2147483647';"
                "  el.style.padding = '8px 14px';"
                "  el.style.borderRadius = '8px';"
                "  el.style.backgroundColor = 'rgba(28,28,30,0.92)';"
                "  el.style.color = '#fff';"
                "  el.style.fontFamily = '-apple-system,BlinkMacSystemFont,sans-serif';"
                "  el.style.fontSize = '12px';"
                "  el.style.lineHeight = '1.4';"
                "  el.style.boxShadow = '0 4px 12px rgba(0,0,0,0.25)';"
                "  document.body.appendChild(el);"
                "  setTimeout(() => el.remove(), 4500);"
                "})();";
            [webView evaluateJavaScript:toastJs completionHandler:nil];
        }
        return;
    }
    if (webView == self.pdfView) {
        [self checkPdf:webView];
        return;
    }
    [webView callAsyncJavaScript:self.smoke arguments:@{} inFrame:nil inContentWorld:WKContentWorld.pageWorld
        completionHandler:^(id result, NSError *error) {
            if (![self entryForView:webView]) return;
            if (error) {
                [self fail:error.userInfo[@"WKJavaScriptExceptionMessage"] ?: error.localizedDescription];
                return;
            }
            if (webView == self.readerView) {
                if (self.smokeReaderClosedViaScript) {
                    self.smokeReaderClosedViaScript = NO;
                    return;
                }
                if (!self.writerSmoke && self.smokeReadersClosed == 0) {
                    [self startSmokeReaderPdfPreviewWithAttempt:0];
                    return;
                }
                [self closeSmokeReader];
                return;
            }
            NSNumber *translateID = [self translateIDForWindow:webView.window];
            if (translateID) {
                self.translateSmoke[translateID] = @"passed";
                return;
            }
            if (identifier) return;
            self.status = 0;
            fprintf(stderr, "WKWebView %s\n", [result description].UTF8String);
            if (self.smokeStartedAt > 0) {
                NSTimeInterval elapsed = NSProcessInfo.processInfo.systemUptime - self.smokeStartedAt;
                fprintf(stderr, "WKWebView smoke finished in %.2fs (timeout=%llus)\n",
                    elapsed, smokeWatchdogSeconds());
            }
            if (self.smokeTerminateOnFinish) [NSApp terminate:nil];
            else [self.window close];
        }];
}

- (void)checkPdf:(WKWebView *)webView {
    // The preview script calls cancel from the actual Close button.
    NSString *script =
        @"const raw = window.webkit.messageHandlers.morrow;"
        "if (window.morrow || !window.receiptPdf) throw Error('PDF preload is not isolated');"
        "let refused = false;"
        "try { await raw.postMessage({operation:'invoke', channel:'receipt-pdf:bytes', payload:{}}); }"
        "catch (error) { refused = String(error.message ?? error) === 'Invalid payload'; }"
        "if (!refused) throw Error('PDF accepted an invalid payload');"
        "while (document.querySelector('#save').disabled) await new Promise(r => setTimeout(r, 25));"
        "if (!document.querySelector('canvas') || await receiptPdf.bytes() !== null) throw Error('PDF bytes or rendering did not round-trip');"
        "for (const path of ['cmaps/Adobe-CNS1-UCS2.bcmap', 'standard_fonts/LiberationSans-Regular.ttf']) {"
        "const resource = await fetch('./vendor/pdfjs/' + path);"
        "const type = resource.headers.get('content-type');"
        "const length = (await resource.arrayBuffer()).byteLength;"
        "if (!resource.ok || type !== 'application/octet-stream' || !length)"
        " throw Error('PDF resource did not load: ' + path + ' (' + [resource.status, type, length] + ')');"
        "}"
        "location.href = 'morrow://local/renderer/index.html';"
        "await new Promise(r => setTimeout(r, 100));"
        "if (!location.pathname.endsWith('/receipt-pdf-preview.html')) throw Error('PDF navigated to the shell');"
        "await raw.postMessage({operation:'invoke', channel:'pdf:smokeReady'});"
        "document.querySelector('#cancel').click();";
    [webView callAsyncJavaScript:script arguments:@{} inFrame:nil inContentWorld:WKContentWorld.pageWorld
        completionHandler:^(__unused id result, NSError *error) {
            if (error && webView == self.pdfView) [self fail:error.userInfo[@"WKJavaScriptExceptionMessage"] ?: error.localizedDescription];
        }];
}

- (void)view:(WKWebView *)webView failed:(NSString *)error {
    if (webView == self.receiptRenderView) {
        [self clearReceiptRenderView];
        if (self.smoke.length) [self fail:error];
        else {
            fprintf(stderr, "%s\n", error.UTF8String);
            NSBeep();
        }
        return;
    }
    if (![self entryForView:webView]) return;
    NSNumber *identifier = [self composeIDForWindow:webView.window];
    if (identifier && !self.smoke.length) {
        fprintf(stderr, "%s\n", error.UTF8String);
        [self.composeWindows[identifier].window close];
        return;
    }
    NSNumber *translateID = [self translateIDForWindow:webView.window];
    if (translateID && !self.smoke.length) {
        fprintf(stderr, "%s\n", error.UTF8String);
        [self.translateWindows[translateID] close];
        return;
    }
    if (webView == self.pdfView && !self.smoke.length) {
        fprintf(stderr, "%s\n", error.UTF8String);
        [self.pdfWindow close];
        return;
    }
    if (webView == self.readerView && !self.smoke.length) {
        fprintf(stderr, "%s\n", error.UTF8String);
        [self.readerWindow close];
        return;
    }
    [self fail:error];
}

- (void)webView:(WKWebView *)webView didFailProvisionalNavigation:(__unused WKNavigation *)navigation
    withError:(NSError *)error {
    if (![error.domain isEqualToString:NSURLErrorDomain] || error.code != NSURLErrorCancelled) {
        [self view:webView failed:error.localizedDescription];
    }
}

- (void)webView:(WKWebView *)webView didFailNavigation:(__unused WKNavigation *)navigation
    withError:(NSError *)error {
    if (![error.domain isEqualToString:NSURLErrorDomain] || error.code != NSURLErrorCancelled) {
        [self view:webView failed:error.localizedDescription];
    }
}

- (void)reloadRecoveredWebView:(WKWebView *)webView {
    NSURL *entry = [self entryForView:webView];
    if (!entry || self.terminating) return;
    if (webView.URL && [webView.URL isEqual:entry]) {
        [webView reload];
    } else {
        [webView loadRequest:[NSURLRequest requestWithURL:entry]];
    }
}

- (void)showWebViewRecoveryExhaustedAlert:(WKWebView *)webView {
    NSWindow *hostWindow = webView.window;
    NSAlert *alert = [NSAlert new];
    alert.alertStyle = NSAlertStyleWarning;
    alert.messageText = @"This view stopped responding repeatedly.";
    alert.informativeText = @"Automatic reload was paused to preserve your open windows and drafts. You can retry reloading now or dismiss this notice.";
    [alert addButtonWithTitle:@"Reload View"];
    [alert addButtonWithTitle:@"Dismiss"];
    __weak MorrowWebView *weakSelf = self;
    __weak WKWebView *weakView = webView;
    void (^handleResp)(NSModalResponse) = ^(NSModalResponse resp) {
        MorrowWebView *strongSelf = weakSelf;
        WKWebView *strongView = weakView;
        if (!strongSelf || !strongView) return;
        NSValue *key = [NSValue valueWithNonretainedObject:strongView];
        NSMutableDictionary *state = strongSelf.webViewRecoveryState[key];
        state[@"alertOpen"] = @NO;
        if (resp == NSAlertFirstButtonReturn) {
            state[@"count"] = @0;
            state[@"windowStart"] = @(NSProcessInfo.processInfo.systemUptime);
            state[@"showToast"] = @YES;
            [strongSelf reloadRecoveredWebView:strongView];
        }
    };
    if (hostWindow && hostWindow.isVisible && !hostWindow.attachedSheet) {
        [alert beginSheetModalForWindow:hostWindow completionHandler:handleResp];
    } else {
        handleResp([alert runModal]);
    }
}

- (void)webViewWebContentProcessDidTerminate:(WKWebView *)webView {
    if (self.smoke.length) {
        [self view:webView failed:@"WKWebView content process exited"];
        return;
    }
    if (webView == self.receiptRenderView) {
        [self clearReceiptRenderView];
        fprintf(stderr, "WKWebView receipt render process exited; cleaned up\n");
        NSBeep();
        return;
    }
    if (webView == self.pdfView) {
        fprintf(stderr, "WKWebView PDF preview process exited; closing preview\n");
        [self.pdfWindow close];
        return;
    }
    if (![self entryForView:webView] || self.terminating) return;
    [self cancelPendingRepliesForWebView:webView reason:@"WebView content process restarted"];

    NSValue *viewKey = [NSValue valueWithNonretainedObject:webView];
    NSTimeInterval now = NSProcessInfo.processInfo.systemUptime;
    NSMutableDictionary *state = self.webViewRecoveryState[viewKey];
    if (!state) {
        state = [@{ @"count": @0, @"windowStart": @(now), @"recovering": @NO, @"alertOpen": @NO, @"showToast": @NO } mutableCopy];
        self.webViewRecoveryState[viewKey] = state;
    }
    NSTimeInterval windowStart = [state[@"windowStart"] doubleValue];
    if (now - windowStart >= 60.0) {
        state[@"windowStart"] = @(now);
        state[@"count"] = @0;
    }
    if ([state[@"recovering"] boolValue]) return;

    NSUInteger count = [state[@"count"] unsignedIntegerValue];
    if (count < 3) {
        count += 1;
        state[@"count"] = @(count);
        state[@"recovering"] = @YES;
        state[@"showToast"] = @YES;
        uint64_t delayMs = (count == 1) ? 250 : ((count == 2) ? 750 : 1500);
        fprintf(stderr, "WKWebView content process exited; reloading in-place (attempt %lu/3 after %llums)\n",
            (unsigned long)count, delayMs);
        __weak MorrowWebView *weakSelf = self;
        __weak WKWebView *weakView = webView;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(delayMs * NSEC_PER_MSEC)), dispatch_get_main_queue(), ^{
            MorrowWebView *strongSelf = weakSelf;
            WKWebView *strongView = weakView;
            if (!strongSelf || !strongView) return;
            NSValue *k = [NSValue valueWithNonretainedObject:strongView];
            NSMutableDictionary *st = strongSelf.webViewRecoveryState[k];
            st[@"recovering"] = @NO;
            [strongSelf reloadRecoveredWebView:strongView];
        });
        return;
    }

    fprintf(stderr, "WKWebView content process exited repeatedly; auto-reload paused without closing window\n");
    if (![state[@"alertOpen"] boolValue]) {
        state[@"alertOpen"] = @YES;
        [self showWebViewRecoveryExhaustedAlert:webView];
    }
}

@end

static BOOL isUrlLikeArg(const char *arg) {
    if (!arg || arg[0] == '/' || arg[0] == '.' || arg[0] == '-') return NO;
    const char *colon = strchr(arg, ':');
    if (!colon || colon == arg) return NO;
    for (const char *p = arg; p < colon; p++) {
        unsigned char c = (unsigned char)*p;
        BOOL ok = (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z')
            || (p > arg && ((c >= '0' && c <= '9') || c == '+' || c == '-' || c == '.'));
        if (!ok) return NO;
    }
    return YES;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc < 2) return 1;
        BOOL writerSmoke = NO;
        BOOL liveSmoke = NO;
        BOOL fixtureSmoke = NO;
        BOOL liveMode = NO;
        NSString *dataStoreId = nil;
        NSMutableArray<NSString *> *pendingLinks = [NSMutableArray new];
        for (int i = 2; i < argc; i++) {
            const char *arg = argv[i];
            if (strcmp(arg, "--writer-smoke") == 0) {
                if (writerSmoke || liveSmoke || fixtureSmoke || liveMode) return 1;
                writerSmoke = YES;
            } else if (strcmp(arg, "--live-smoke") == 0) {
                if (writerSmoke || liveSmoke || fixtureSmoke || liveMode) return 1;
                liveSmoke = YES;
            } else if (strcmp(arg, "--smoke") == 0) {
                if (writerSmoke || liveSmoke || fixtureSmoke || liveMode) return 1;
                fixtureSmoke = YES;
            } else if (strcmp(arg, "--live") == 0) {
                if (writerSmoke || liveSmoke || fixtureSmoke || liveMode) return 1;
                liveMode = YES;
            } else if (strcmp(arg, "--data-store-id") == 0) {
                if (dataStoreId || i + 1 >= argc) return 1;
                NSString *rawUuid = [NSString stringWithUTF8String:argv[++i]];
                if (!rawUuid.length || ![[NSUUID alloc] initWithUUIDString:rawUuid]) return 1;
                dataStoreId = rawUuid;
            } else if (strncasecmp(arg, "morrow-message:", 15) == 0) {
                NSString *urlString = [NSString stringWithUTF8String:arg];
                if (urlString.length && pendingLinks.count < 8) [pendingLinks addObject:urlString];
            } else if (isUrlLikeArg(arg)) {
                // Ignore non-morrow-message: URLs on cold start.
            } else {
                return 1;
            }
        }
        BOOL anySmoke = writerSmoke || liveSmoke || fixtureSmoke;
        if (dataStoreId && (!liveMode || anySmoke)) return 1;
        if (anySmoke) {
            // Avoid NSSpellServer XPC candidate-generation stalls on contended CI VMs during automated smoke runs.
            [NSUserDefaults.standardUserDefaults registerDefaults:@{
                @"WebContinuousSpellCheckingEnabled": @NO,
                @"WebAutomaticSpellingCorrectionEnabled": @NO,
                @"WebGrammarCheckingEnabled": @NO,
                @"NSAutomaticSpellingCorrectionEnabled": @NO,
                @"NSAutomaticTextCompletionEnabled": @NO,
                @"NSAutomaticQuoteSubstitutionEnabled": @NO,
                @"NSAutomaticDashSubstitutionEnabled": @NO,
            }];
        }
        signal(SIGPIPE, SIG_IGN);
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:anySmoke ? NSApplicationActivationPolicyAccessory : NSApplicationActivationPolicyRegular];
        MorrowWebView *host = [MorrowWebView new];
        host.dataStoreId = dataStoreId;
        host.pendingMessageLinks = pendingLinks;
        host.coldStartLinkCount = pendingLinks.count;
        host.initialPasteboardChangeCount = [NSPasteboard generalPasteboard].changeCount;
        NSString *root = [NSFileManager.defaultManager stringWithFileSystemRepresentation:argv[1]
            length:strlen(argv[1])];
        // Match the asset path normalization, including macOS aliases such as /var.
        host.root = root.stringByResolvingSymlinksInPath.stringByStandardizingPath;
        NSString *scripts = [host.root stringByAppendingPathComponent:@"rust/desktop-macos/src"];
        NSString *preload = [NSString stringWithContentsOfFile:[scripts stringByAppendingPathComponent:@"preload.js"]
            encoding:NSUTF8StringEncoding error:nil];
        NSString *events = [NSString stringWithContentsOfFile:[host.root stringByAppendingPathComponent:@"rust/desktop-fixture/events.js"]
            encoding:NSUTF8StringEncoding error:nil];
        if (anySmoke) {
            NSString *smokePath = liveSmoke ? @"rust/desktop-macos/src/live-smoke.js"
                : (writerSmoke ? @"rust/desktop-fixture/writer-smoke.js" : @"rust/desktop-fixture/smoke.js");
            host.smoke = [NSString stringWithContentsOfFile:[host.root stringByAppendingPathComponent:smokePath]
                encoding:NSUTF8StringEncoding error:nil];
        }
        if (!preload.length || !events.length || (anySmoke && !host.smoke.length)) {
            fprintf(stderr, "Unable to read WKWebView fixture scripts\n");
            return 1;
        }
        host.preload = [NSString stringWithFormat:@"(() => {\n%@\n%@\n})();", events, preload];
        host.status = anySmoke ? 1 : 0;
        host.writerSmoke = writerSmoke;
        host.liveSmoke = liveSmoke;
        host.liveMode = liveMode;
        [host startStdinReaderThread];
        app.delegate = host;
        [app run];
        return host.status;
    }
}
