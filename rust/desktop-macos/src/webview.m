#import <AppKit/AppKit.h>
#import <WebKit/WebKit.h>

#include <signal.h>

@interface MorrowWebView : NSObject <NSApplicationDelegate, NSWindowDelegate, WKNavigationDelegate,
                                      WKURLSchemeHandler, WKScriptMessageHandlerWithReply>
@property(nonatomic, strong) NSWindow *window;
@property(nonatomic, strong) WKWebView *webView;
@property(nonatomic, copy) NSString *root;
@property(nonatomic, copy) NSString *preload;
@property(nonatomic, copy) NSString *smoke;
@property(nonatomic, strong) NSURL *entry;
@property(nonatomic) int status;
- (void)fail:(NSString *)message;
@end

@implementation MorrowWebView

- (void)applicationDidFinishLaunching:(__unused NSNotification *)notification {
    self.entry = [NSURL URLWithString:@"morrow://local/renderer/index.html"];
    WKWebViewConfiguration *config = [WKWebViewConfiguration new];
    config.websiteDataStore = [WKWebsiteDataStore nonPersistentDataStore];
    [config setURLSchemeHandler:self forURLScheme:@"morrow"];
    [config.userContentController addScriptMessageHandlerWithReply:self
        contentWorld:WKContentWorld.pageWorld name:@"morrow"];
    WKUserScript *script = [[WKUserScript alloc] initWithSource:self.preload
        injectionTime:WKUserScriptInjectionTimeAtDocumentStart forMainFrameOnly:YES];
    [config.userContentController addUserScript:script];

    NSRect frame = NSMakeRect(0, 0, 1160, 760);
    self.webView = [[WKWebView alloc] initWithFrame:frame configuration:config];
    self.webView.navigationDelegate = self;
    self.window = [[NSWindow alloc] initWithContentRect:frame
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskResizable
        backing:NSBackingStoreBuffered defer:NO];
    self.window.releasedWhenClosed = NO;
    self.window.title = @"Morrow Mail — native fixture";
    self.window.delegate = self;
    self.window.contentView = self.webView;
    [self.window center];
    [self.window makeKeyAndOrderFront:nil];
    [self.webView loadRequest:[NSURLRequest requestWithURL:self.entry]];
    if (self.smoke.length) {
        __weak MorrowWebView *weakSelf = self;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            if (weakSelf.webView) [weakSelf fail:@"WKWebView smoke timed out"];
        });
    }
}

- (void)windowWillClose:(__unused NSNotification *)notification {
    [self.webView.configuration.userContentController removeScriptMessageHandlerForName:@"morrow"
        contentWorld:WKContentWorld.pageWorld];
    self.webView.navigationDelegate = nil;
    [self.webView stopLoading];
    self.window.contentView = nil;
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

- (void)webView:(__unused WKWebView *)webView decidePolicyForNavigationAction:(WKNavigationAction *)action
    decisionHandler:(void (^)(WKNavigationActionPolicy))decide {
    BOOL trusted = action.targetFrame.mainFrame && [action.request.URL isEqual:self.entry];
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
        && !url.port && !url.query && [task.request.HTTPMethod isEqualToString:@"GET"];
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

- (void)userContentController:(__unused WKUserContentController *)controller
    didReceiveScriptMessage:(WKScriptMessage *)message replyHandler:(void (^)(id, NSString *))reply {
    if (!self.webView || message.webView != self.webView || !message.frameInfo.mainFrame
        || ![message.frameInfo.request.URL isEqual:self.entry]) {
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
    // The Rust parent answers one bounded fixture request per line.
    if (fwrite(data.bytes, 1, data.length, stdout) != data.length
        || fputc('\n', stdout) == EOF || fflush(stdout) == EOF) {
        reply(nil, @"Rust bridge failed");
        return;
    }
    char *line = NULL;
    size_t capacity = 0;
    ssize_t length = getline(&line, &capacity, stdin);
    NSData *bytes = length > 0 ? [NSData dataWithBytes:line length:(NSUInteger)length] : nil;
    free(line);
    id result = bytes ? [NSJSONSerialization JSONObjectWithData:bytes options:0 error:nil] : nil;
    if (![result isKindOfClass:NSDictionary.class] || (!result[@"value"] && !result[@"error"])) {
        reply(nil, @"Rust bridge failed");
        return;
    }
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
            if (!self.webView) return;
            if (error) {
                [self fail:error.userInfo[@"WKJavaScriptExceptionMessage"] ?: error.localizedDescription];
                return;
            }
            self.status = 0;
            fprintf(stderr, "WKWebView %s\n", [result description].UTF8String);
            [self.window close];
        }];
}

- (void)webView:(__unused WKWebView *)webView didFailProvisionalNavigation:(__unused WKNavigation *)navigation
    withError:(NSError *)error {
    [self fail:error.localizedDescription];
}

- (void)webViewWebContentProcessDidTerminate:(__unused WKWebView *)webView {
    [self fail:@"WKWebView content process exited"];
}

@end

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc < 2 || argc > 3 || (argc == 3 && strcmp(argv[2], "--smoke") != 0)) return 1;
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
            host.smoke = [NSString stringWithContentsOfFile:[host.root stringByAppendingPathComponent:@"rust/desktop-fixture/smoke.js"]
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
