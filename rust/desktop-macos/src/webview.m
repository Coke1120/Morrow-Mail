#import <AppKit/AppKit.h>
#import <WebKit/WebKit.h>

#include <signal.h>

@interface MorrowWebView : NSObject <NSApplicationDelegate, NSWindowDelegate, WKNavigationDelegate,
                                      WKURLSchemeHandler, WKScriptMessageHandlerWithReply>
@property(nonatomic, strong) NSWindow *window;
@property(nonatomic, strong) WKWebView *webView;
@property(nonatomic, strong) NSWindow *readerWindow;
@property(nonatomic, strong) WKWebView *readerView;
@property(nonatomic, strong) NSURL *readerEntry;
@property(nonatomic) NSUInteger smokeReadersClosed;
@property(nonatomic, copy) NSString *root;
@property(nonatomic, copy) NSString *preload;
@property(nonatomic, copy) NSString *smoke;
@property(nonatomic, strong) NSURL *entry;
@property(nonatomic) int status;
- (void)fail:(NSString *)message;
- (NSDictionary *)rustReply:(NSDictionary *)request;
@end

@implementation MorrowWebView

- (WKWebView *)makeWebView:(NSRect)frame {
    WKWebViewConfiguration *config = [WKWebViewConfiguration new];
    config.websiteDataStore = [WKWebsiteDataStore nonPersistentDataStore];
    [config setURLSchemeHandler:self forURLScheme:@"morrow"];
    [config.userContentController addScriptMessageHandlerWithReply:self
        contentWorld:WKContentWorld.pageWorld name:@"morrow"];
    WKUserScript *script = [[WKUserScript alloc] initWithSource:self.preload
        injectionTime:WKUserScriptInjectionTimeAtDocumentStart forMainFrameOnly:YES];
    [config.userContentController addUserScript:script];

    WKWebView *view = [[WKWebView alloc] initWithFrame:frame configuration:config];
    view.navigationDelegate = self;
    return view;
}

- (NSWindow *)makeWindow:(NSRect)frame view:(WKWebView *)view {
    NSWindow *window = [[NSWindow alloc] initWithContentRect:frame
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskResizable
        backing:NSBackingStoreBuffered defer:NO];
    window.releasedWhenClosed = NO;
    window.delegate = self;
    window.contentView = view;
    [window center];
    return window;
}

- (void)applicationDidFinishLaunching:(__unused NSNotification *)notification {
    self.entry = [NSURL URLWithString:@"morrow://local/renderer/index.html"];
    self.readerEntry = [NSURL URLWithString:[self.entry.absoluteString stringByAppendingString:@"?role=reader"]];
    NSRect frame = NSMakeRect(0, 0, 1160, 760);
    self.webView = [self makeWebView:frame];
    self.window = [self makeWindow:frame view:self.webView];
    self.window.title = @"Morrow Mail — native fixture";
    [self.window makeKeyAndOrderFront:nil];
    [self.webView loadRequest:[NSURLRequest requestWithURL:self.entry]];
    if (self.smoke.length) {
        __weak MorrowWebView *weakSelf = self;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            if (weakSelf.webView) [weakSelf fail:@"WKWebView smoke timed out"];
        });
    }
}

- (void)openReader {
    NSRect frame = NSMakeRect(0, 0, 900, 680);
    self.readerView = [self makeWebView:frame];
    self.readerWindow = [self makeWindow:frame view:self.readerView];
    [self.readerWindow bind:NSTitleBinding toObject:self.readerView withKeyPath:@"title" options:nil];
    [self.window addChildWindow:self.readerWindow ordered:NSWindowAbove];
    [self.readerWindow makeKeyAndOrderFront:nil];
    [self.readerView loadRequest:[NSURLRequest requestWithURL:self.readerEntry]];
}

- (void)releaseView:(WKWebView *)view fromWindow:(NSWindow *)window {
    [view.configuration.userContentController removeScriptMessageHandlerForName:@"morrow"
        contentWorld:WKContentWorld.pageWorld];
    view.navigationDelegate = nil;
    [view stopLoading];
    window.contentView = nil;
}

- (void)windowWillClose:(NSNotification *)notification {
    if (notification.object == self.readerWindow) {
        [self.readerWindow unbind:NSTitleBinding];
        [self.window removeChildWindow:self.readerWindow];
        [self releaseView:self.readerView fromWindow:self.readerWindow];
        self.readerView = nil;
        self.readerWindow = nil;
        [self rustReply:@{@"source": @"readerClosed"}];
        [self.window makeKeyWindow];
        return;
    }
    [self.readerWindow close];
    [self releaseView:self.webView fromWindow:self.window];
    self.webView = nil;
    [NSApp stop:nil];
    // Async WebKit callbacks can close the window while AppKit is waiting for an event.
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:0 context:nil subtype:0 data1:0 data2:0] atStart:NO];
}

- (void)fail:(NSString *)message {
    fprintf(stderr, "%s\n", message.UTF8String);
    self.status = 1;
    [self.window close];
}

- (NSURL *)entryForView:(WKWebView *)view {
    if (!view) return nil;
    if (view == self.webView) return self.entry;
    if (view == self.readerView) return self.readerEntry;
    return nil;
}

- (void)webView:(WKWebView *)webView decidePolicyForNavigationAction:(WKNavigationAction *)action
    decisionHandler:(void (^)(WKNavigationActionPolicy))decide {
    BOOL trusted = action.targetFrame.mainFrame && [action.request.URL isEqual:[self entryForView:webView]];
    decide(trusted ? WKNavigationActionPolicyAllow : WKNavigationActionPolicyCancel);
}

- (void)webView:(__unused WKWebView *)webView startURLSchemeTask:(id<WKURLSchemeTask>)task {
    NSURL *url = task.request.URL;
    NSString *path = url.path;
    NSDictionary *mimeTypes = @{
        @"html": @"text/html", @"js": @"application/javascript", @"css": @"text/css",
        @"svg": @"image/svg+xml", @"json": @"application/json", @"png": @"image/png",
        @"woff2": @"font/woff2"
    };
    NSString *file = path.length > 1
        ? [[self.root stringByAppendingPathComponent:[path substringFromIndex:1]]
                stringByResolvingSymlinksInPath].stringByStandardizingPath
        : @"";
    BOOL asset = [file hasPrefix:[self.root stringByAppendingString:@"/renderer/"]]
        || [file hasPrefix:[self.root stringByAppendingString:@"/shared/"]]
        || [file hasPrefix:[self.root stringByAppendingString:@"/resources/"]];
    NSString *mime = mimeTypes[file.pathExtension];
    BOOL local = [url.host isEqualToString:@"local"] && !url.user && !url.password
        && !url.port && (!url.query || [url isEqual:self.readerEntry])
        && [task.request.HTTPMethod isEqualToString:@"GET"];
    NSData *data = local && asset && mime ? [NSData dataWithContentsOfFile:file] : nil;
    if (!data) {
        [task didFailWithError:[NSError errorWithDomain:NSURLErrorDomain code:NSURLErrorFileDoesNotExist
            userInfo:nil]];
        return;
    }
    [task didReceiveResponse:[[NSURLResponse alloc] initWithURL:url MIMEType:mime
        expectedContentLength:(NSInteger)data.length textEncodingName:nil]];
    [task didReceiveData:data];
    [task didFinish];
}

- (void)webView:(__unused WKWebView *)webView stopURLSchemeTask:(__unused id<WKURLSchemeTask>)task {}

- (NSDictionary *)rustReply:(NSDictionary *)request {
    NSData *data = [NSJSONSerialization dataWithJSONObject:request options:0 error:nil];
    if (!data) return nil;
    // The Rust parent answers one bounded fixture request per line.
    if (fwrite(data.bytes, 1, data.length, stdout) != data.length
        || fputc('\n', stdout) == EOF || fflush(stdout) == EOF) {
        return nil;
    }
    char *line = NULL;
    size_t capacity = 0;
    ssize_t length = getline(&line, &capacity, stdin);
    NSData *bytes = length > 0 ? [NSData dataWithBytes:line length:(NSUInteger)length] : nil;
    free(line);
    id result = bytes ? [NSJSONSerialization JSONObjectWithData:bytes options:0 error:nil] : nil;
    return [result isKindOfClass:NSDictionary.class] ? result : nil;
}

- (void)userContentController:(__unused WKUserContentController *)controller
    didReceiveScriptMessage:(WKScriptMessage *)message replyHandler:(void (^)(id, NSString *))reply {
    NSURL *entry = [self entryForView:message.webView];
    if (!entry || !message.frameInfo.mainFrame || ![message.frameInfo.request.URL isEqual:entry]) {
        reply(nil, @"Unsupported channel");
        return;
    }
    if (![message.body isKindOfClass:NSDictionary.class]
        || ![NSJSONSerialization isValidJSONObject:message.body]) {
        reply(nil, @"Invalid bridge request");
        return;
    }
    NSData *data = [NSJSONSerialization dataWithJSONObject:message.body options:0 error:nil];
    if (!data || data.length > 4096) {
        reply(nil, @"Invalid bridge request");
        return;
    }
    BOOL reader = message.webView == self.readerView;
    if (!reader && self.smoke.length && [message.body[@"channel"] isEqual:@"reader:smokeStatus"]) {
        reply(@(self.smokeReadersClosed), nil);
        return;
    }
    NSDictionary *result = [self rustReply:@{
        @"source": reader ? @"reader" : @"main", @"request": message.body
    }];
    if (!result[@"value"] && !result[@"error"]) {
        reply(nil, @"Rust bridge failed");
        return;
    }
    if ([result[@"openReader"] boolValue]) [self openReader];
    reply(result[@"value"], result[@"error"]);
    if (result[@"syncStatus"]) {
        [self.webView callAsyncJavaScript:@"window.__morrowFixtureSyncStatus(data)"
            arguments:@{@"data": result[@"syncStatus"]} inFrame:nil
            inContentWorld:WKContentWorld.pageWorld completionHandler:nil];
    }
}

- (void)webView:(WKWebView *)webView didFinishNavigation:(__unused WKNavigation *)navigation {
    if (!self.smoke.length) return;
    [webView callAsyncJavaScript:self.smoke arguments:@{} inFrame:nil inContentWorld:WKContentWorld.pageWorld
        completionHandler:^(id result, NSError *error) {
            if (![self entryForView:webView]) return;
            if (error) {
                [self fail:error.userInfo[@"WKJavaScriptExceptionMessage"] ?: error.localizedDescription];
                return;
            }
            if (webView == self.readerView) {
                [self.readerWindow performClose:nil];
                if (self.readerWindow) {
                    [self fail:@"Native Reader did not close"];
                    return;
                }
                self.smokeReadersClosed++;
                return;
            }
            self.status = 0;
            fprintf(stderr, "WKWebView %s\n", [result description].UTF8String);
            [self.window close];
        }];
}

- (void)view:(WKWebView *)webView failed:(NSString *)error {
    if (![self entryForView:webView]) return;
    if (webView == self.readerView && !self.smoke.length) {
        fprintf(stderr, "%s\n", error.UTF8String);
        [self.readerWindow close];
        return;
    }
    [self fail:error];
}

- (void)webView:(WKWebView *)webView didFailProvisionalNavigation:(__unused WKNavigation *)navigation
    withError:(NSError *)error {
    [self view:webView failed:error.localizedDescription];
}

- (void)webViewWebContentProcessDidTerminate:(WKWebView *)webView {
    [self view:webView failed:@"WKWebView content process exited"];
}

@end

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc < 2 || argc > 3) return 1;
        BOOL writerSmoke = argc == 3 && strcmp(argv[2], "--writer-smoke") == 0;
        if (argc == 3 && !writerSmoke && strcmp(argv[2], "--smoke") != 0) return 1;
        signal(SIGPIPE, SIG_IGN);
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        MorrowWebView *host = [MorrowWebView new];
        NSString *root = [NSFileManager.defaultManager stringWithFileSystemRepresentation:argv[1]
            length:strlen(argv[1])];
        // Match the asset path normalization, including macOS aliases such as /var.
        host.root = root.stringByResolvingSymlinksInPath.stringByStandardizingPath;
        NSString *scripts = [host.root stringByAppendingPathComponent:@"rust/desktop-macos/src"];
        NSString *preload = [NSString stringWithContentsOfFile:[scripts stringByAppendingPathComponent:@"preload.js"]
            encoding:NSUTF8StringEncoding error:nil];
        NSString *events = [NSString stringWithContentsOfFile:[host.root stringByAppendingPathComponent:@"rust/desktop-fixture/events.js"]
            encoding:NSUTF8StringEncoding error:nil];
        if (argc == 3) {
            NSString *smokePath = writerSmoke ? @"rust/desktop-fixture/writer-smoke.js" : @"rust/desktop-fixture/smoke.js";
            host.smoke = [NSString stringWithContentsOfFile:[host.root stringByAppendingPathComponent:smokePath]
                encoding:NSUTF8StringEncoding error:nil];
        }
        if (!preload.length || !events.length || (argc == 3 && !host.smoke.length)) {
            fprintf(stderr, "Unable to read WKWebView fixture scripts\n");
            return 1;
        }
        host.preload = [NSString stringWithFormat:@"(() => {\n%@\n%@\n})();", events, preload];
        host.status = argc == 3 ? 1 : 0;
        app.delegate = host;
        [app run];
        return host.status;
    }
}
