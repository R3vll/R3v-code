using System;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;

internal static class GuiHost
{
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int MessageBox(IntPtr parent, string message, string title, uint options);

    [STAThread]
    private static int Main()
    {
        try
        {
            var executable = Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "r3v_code.exe");
            if (!File.Exists(executable))
                throw new FileNotFoundException("Reinstall R3v-code to restore r3v_code.exe.", executable);

            var start = new ProcessStartInfo
            {
                FileName = executable,
                Arguments = "--gui",
                UseShellExecute = false,
                CreateNoWindow = true,
                RedirectStandardError = true,
            };
            using (var child = Process.Start(start))
            {
                if (child == null)
                    throw new InvalidOperationException("Could not start r3v_code.exe.");
                var details = child.StandardError.ReadToEnd();
                child.WaitForExit();
                if (child.ExitCode != 0)
                    throw new InvalidOperationException(string.IsNullOrWhiteSpace(details)
                        ? "The desktop app exited while starting."
                        : details.Trim());
            }
            return 0;
        }
        catch (Exception error)
        {
            MessageBox(IntPtr.Zero, error.Message, "Could not open R3v-code Desktop", 0x10);
            return 1;
        }
    }
}
