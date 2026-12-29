$ErrorActionPreference = "Stop"

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Drawing;
using System.Drawing.Imaging;

public static class OxideCapture2 {
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT lpRect);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hwnd, int n);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int X, Y, Width, Height; }

    public static void Capture(string exe, string outPng) {
        var psi = new System.Diagnostics.ProcessStartInfo();
        psi.FileName = exe;
        psi.UseShellExecute = false;
        var proc = System.Diagnostics.Process.Start(psi);
        System.Threading.Thread.Sleep(2500);
        IntPtr hwnd = proc.MainWindowHandle;
        ShowWindow(hwnd, 9); // SW_SHOW
        SetForegroundWindow(hwnd);
        System.Threading.Thread.Sleep(900); // let it come to front + render
        RECT r; GetWindowRect(hwnd, out r);
        int w = r.Width, h = r.Height;
        Console.WriteLine("window " + w + "x" + h + " at (" + r.X + "," + r.Y + ")");
        var bmp = new Bitmap(w, h);
        var g = Graphics.FromImage(bmp);
        g.CopyFromScreen(r.X, r.Y, 0, 0, new Size(w, h));
        g.Dispose();
        bmp.Save(outPng, ImageFormat.Png);
        Console.WriteLine("saved " + outPng);
        proc.Kill();
    }
}
"@ -ReferencedAssemblies System.Drawing

[OxideCapture2]::Capture("C:\Users\mrgre\Desktop\oxide\target\debug\oxide-ui.exe", "C:\Users\mrgre\Desktop\oxide\tools\screenshot.png")