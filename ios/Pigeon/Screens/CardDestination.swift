import SwiftUI

/// Navigation handoff. `approve` opens review only; it never makes a write.
struct CardDestination: View {
    let id: String
    var approve: Bool = false

    var body: some View { CardScreen(id: id, approve: approve).id(id) }
}
