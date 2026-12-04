#import <AppKit/AppKit.h>
#import <WebKit/WebKit.h>

extern char *morrow_invoke(void *desktop, const char *request);
extern void morrow_free(char *response);

@interface MorrowWebView : NSObject <NSApplicationDelegate, NSWindowDelegate, WKNavigationDelegate,
                                      WKURLSchemeHandler, WKScriptMessageHandlerWithReply>
@property(nonatomic, strong) NSWindow *window;
@property(nonatomic, strong) WKWebView *webView;
@property(nonatomic, copy) NSString *root;
@property(nonatomic, copy) NSString *preload;
@property(nonatomic, copy) NSString *smoke;
@property(nonatomic, strong) NSURL *entry;
@property(nonatomic) void *desktop;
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
            if (weakSelf.desktop) [weakSelf fail:@"WKWebView smoke timed out"];
        });
    }
}

- (void)windowWillClose:(__unused NSNotification *)notification {
    [self.webView.configuration.userContentController removeScriptMessageHandlerForName:@"morrow"
        contentWorld:WKContentWorld.pageWorld];
    self.webView.navigationDelegate = nil;
    [self.webView stopLoading];
    self.desktop = NULL;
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
    if (!self.desktop || message.webView != self.webView || !message.frameInfo.mainFrame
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
    NSString *request = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
    char *response = morrow_invoke(self.desktop, request.UTF8String);
    NSData *bytes = [[NSString stringWithUTF8String:response] dataUsingEncoding:NSUTF8StringEncoding];
    morrow_free(response);
    NSDictionary *result = [NSJSONSerialization JSONObjectWithData:bytes options:0 error:nil];
    reply(result[@"value"], result[@"error"]);
}

- (void)webView:(WKWebView *)webView didFinishNavigation:(__unused WKNavigation *)navigation {
    if (!self.smoke.length) return;
    [webView callAsyncJavaScript:self.smoke arguments:@{} inFrame:nil inContentWorld:WKContentWorld.pageWorld
        completionHandler:^(id result, NSError *error) {
            if (!self.desktop) return;
            if (error) {
                [self fail:error.localizedDescription];
                return;
            }
            self.status = 0;
            printf("%s\n", [result description].UTF8String);
            fflush(stdout);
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

int morrow_run(const char *root, const char *preload, const char *smoke, void *desktop) {
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
            MorrowWebView *host = [MorrowWebView new];
        host.root = [NSFileManager.defaultManager stringWithFileSystemRepresentation:root length:strlen(root)];
        host.smoke = [NSString stringWithUTF8String:smoke];
        host.desktop = desktop;
        host.status = host.smoke.length ? 1 : 0;
        host.preload = [NSString stringWithUTF8String:preload];
        app.delegate = host;
        [app run];
        return host.status;
    }
}
