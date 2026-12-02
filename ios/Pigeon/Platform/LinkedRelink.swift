import AuthenticationServices
import Foundation

/// The web console starts Cloudflare consent for a relink card. `/linked/begin` requires a
/// same-origin JSON POST with a console session cookie; it does not take the app's OAuth bearer.
/// `/linked/callback` renders a result page with a web card link, not an app callback. Opening
/// the web card lets the browser use its own sign-in and leaves native Check as the source of truth.
enum LinkedRelink {
    static func webCardURL(_ card: CardView) -> URL? {
        let ids = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_")
        guard card.writes.contains(where: { $0.action == "linked-relink" }),
              (1...200).contains(card.id.utf8.count),
              card.id.unicodeScalars.allSatisfy({ ids.contains($0) }),
              !card.space.isEmpty,
              let space = card.space.addingPercentEncoding(withAllowedCharacters: ids),
              var parts = URLComponents(url: OAuth.base, resolvingAgainstBaseURL: false) else { return nil }
        // Like the web router, encode the space as one segment, including any dots.
        parts.percentEncodedPath = "/app/\(space)"
        parts.fragment = "card-\(card.id)"
        return parts.url
    }
}

/// Presents the signed-in web card. The grant is checked by the server, never inferred from
/// dismissal. Do not intercept /linked/callback: the server must receive the provider's reply.
@MainActor
final class RelinkConsent {
    private let presenter = WebAuth()
    private var session: ASWebAuthenticationSession?

    func open(card: CardView) throws {
        guard session == nil else { return }
        guard let url = LinkedRelink.webCardURL(card) else {
            throw PlatformError.badResponse("Couldn't open this relink card.")
        }
        let web = ASWebAuthenticationSession(url: url, callbackURLScheme: nil) { [weak self] _, _ in
            Task { @MainActor in self?.session = nil }
        }
        web.presentationContextProvider = presenter
        web.prefersEphemeralWebBrowserSession = false
        session = web
        guard web.start() else {
            session = nil
            throw PlatformError.badResponse("Couldn't show Cloudflare consent. Try again.")
        }
    }

    func close() {
        session?.cancel()
        session = nil
    }
}
