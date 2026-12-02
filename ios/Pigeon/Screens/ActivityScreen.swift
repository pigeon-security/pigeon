import SwiftUI

/// Activity's root. To open a chart mark, call `shell.openThread(id:)` with its row id.
struct ActivityScreen: View {
    var body: some View {
        ContentUnavailableView(
            "Activity", systemImage: "chart.bar.xaxis",
            description: Text("Activity summaries aren't available in the app yet."))
            .navigationTitle("Activity")
    }
}
