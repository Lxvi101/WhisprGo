import Foundation

/// One binary serves both the menu-bar app and the `whisprgo` command line
/// tool. Sharing the signed executable keeps the ChatGPT session, API keys,
/// downloaded models, and MLX kernels available to the CLI without copies.
@main
enum WhisprGoMain {
    static func main() {
        let arguments = Array(CommandLine.arguments.dropFirst())
        if CommandLineTool.handles(arguments) {
            CommandLineTool.runAndExit(arguments: arguments)
        }
        WhisprGoApp.main()
    }
}
