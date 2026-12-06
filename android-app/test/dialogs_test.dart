import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:slopd_control/dialogs.dart';
import 'package:slopd_control/ui.dart';

void main() {
  final dialogs = [
    (
      name: 'launch',
      show: (BuildContext context) => showLaunchDialog(context),
      field: 'Additional tags (one per line)',
      action: 'Start',
    ),
    (
      name: 'fork',
      show: (BuildContext context) => showLaunchDialog(context, fork: true),
      field: 'Additional tags (one per line)',
      action: 'Fork',
    ),
    (
      name: 'send',
      show: (BuildContext context) => showSendDialog(context),
      field: 'Prompt',
      action: 'Send',
    ),
    (
      name: 'tags',
      show: (BuildContext context) => showTagsDialog(context, []),
      field: 'One tag per line',
      action: 'Save',
    ),
  ];
  for (final dialog in dialogs) {
    for (final cancel in [false, true]) {
      testWidgets(
        '${dialog.name} can ${cancel ? 'cancel' : 'submit'} focused input',
        (tester) async {
          Object? result;
          await tester.pumpWidget(
            MaterialApp(
              theme: appTheme(Brightness.light),
              home: Builder(
                builder: (context) => Scaffold(
                  body: TextButton(
                    onPressed: () async => result = await dialog.show(context),
                    child: const Text('Open'),
                  ),
                ),
              ),
            ),
          );
          await tester.tap(find.text('Open'));
          await tester.pumpAndSettle();
          final field = find.widgetWithText(TextField, dialog.field);
          await tester.ensureVisible(field);
          await tester.enterText(field, 'worker');
          await tester.pump();
          await tester.tap(find.text(cancel ? 'Cancel' : dialog.action));
          await tester.pumpAndSettle();
          expect(tester.takeException(), isNull);
          expect(find.byType(AlertDialog), findsNothing);
          expect(result, cancel ? isNull : isNotNull);
        },
      );
    }
  }
}
