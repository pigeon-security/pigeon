import SwiftUI

/// The handoff to the card screen. `approve` is a request to review, never a write.
struct CardDestination: View {
    let id: String
    var approve: Bool = false

    var body: some View {
        ContentUnavailableView {
            Label("Card", systemImage: "rectangle.text.page")
        } description: {
            Text(id).font(Theme.Fonts.id).textSelection(.enabled)
            Text("Card details and approval aren't available in the app yet.")
        }
        .navigationTitle("Card")
        .navigationBarTitleDisplayMode(.inline)
    }
}
