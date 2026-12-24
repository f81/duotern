package so.stencil.platform;

import android.app.Activity;
import android.app.Dialog;
import android.graphics.Color;
import android.os.Build;
import android.os.Bundle;
import android.view.Gravity;
import android.view.Window;
import android.widget.FrameLayout;
import android.widget.ImageView;

/**
 * Stands in for the activity's window while a slow device starts the app. Android says
 * that an app isn't responding once a key press, or the stick of a controller that is
 * never quite still, has waited five seconds for a window of it, and the activity's own
 * shows with native code's first frame. This one looks like the launch screen, whose place
 * it takes, and drops what it gets.
 */
final class LaunchWindow extends Dialog {
    // The size of the icon on Android's launch screen.
    private static final int ICON_DP = 160;

    LaunchWindow(Activity activity) {
        super(activity, android.R.style.Theme_DeviceDefault_NoActionBar);
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setCancelable(false);
        Window window = getWindow();
        window.setWindowAnimations(0);
        // Behind the system's bars too, or the icon isn't in the screen's middle.
        window.setStatusBarColor(Color.TRANSPARENT);
        window.setNavigationBarColor(Color.TRANSPARENT);
        if (Build.VERSION.SDK_INT >= 30) {
            window.setDecorFitsSystemWindows(false);
        }
        ImageView icon = new ImageView(getContext());
        icon.setImageDrawable(getContext().getApplicationInfo()
                .loadIcon(getContext().getPackageManager()));
        int side = (int) (ICON_DP * getContext().getResources().getDisplayMetrics().density);
        FrameLayout screen = new FrameLayout(getContext());
        screen.addView(icon, new FrameLayout.LayoutParams(side, side, Gravity.CENTER));
        setContentView(screen);
    }
}
